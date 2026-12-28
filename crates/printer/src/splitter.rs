//! Takes the byte stream from the host apart into PJL commands and jobs.

use crate::Language;

/// The universal exit language, which ends whatever came before it.
const UEL: &[u8] = b"\x1b%-12345X";
const END_OF_JOB: u8 = 0x04;
const MAX_LINE: usize = 1024;
/// Starts Adobe's tagged binary protocol, which quotes control characters.
const TAGGED: [u8; 2] = [0x01, b'M'];
const QUOTE: u8 = 0x01;
/// A longer job goes on in another one.
pub const MAX_JOB: usize = 256 << 20;

#[derive(PartialEq, Eq, Debug)]
pub enum Event {
    /// A PJL command without its `@PJL` and line end.
    Command(String),
    Data(Language, Vec<u8>),
}

/// Codes for `Language` in save states, 0 for a job that has not said.
const LANGUAGES: [Language; 5] = [Language::PostScript, Language::Pcl, Language::PclXl, Language::Text, Language::Other];

#[derive(snapshot::Snap)]
pub struct Splitter {
    /// How much of a UEL has come in.
    uel: usize,
    /// The start of what may be a PJL command.
    line: Vec<u8>,
    in_data: bool,
    data: Vec<u8>,
    /// How many of its first bytes are blank.
    blank: usize,
    language: u8,
    tagged: bool,
    quoted: bool,
    #[snap(skip)]
    max_job: usize,
}

impl Default for Splitter {
    fn default() -> Self {
        Splitter::with_limit(MAX_JOB)
    }
}

impl Splitter {
    pub fn with_limit(max_job: usize) -> Splitter {
        Splitter { uel: 0, line: Vec::new(), in_data: false, data: Vec::new(), blank: 0, language: 0, tagged: false, quoted: false, max_job }
    }

    /// Whether a save state made sense.
    pub fn valid(&self) -> bool {
        self.uel < UEL.len() && self.blank <= self.data.len()
    }

    /// Whether a job or a command is only partly here.
    pub fn pending(&self) -> bool {
        self.uel > 0 || self.in_data || !self.line.is_empty()
    }

    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Event>) {
        for &b in bytes {
            if b == UEL[self.uel] {
                self.uel += 1;
                if self.uel == UEL.len() {
                    self.uel = 0;
                    self.finish(out);
                }
                continue;
            }
            self.flush_uel(out);
            if b == UEL[0] {
                self.uel = 1;
            } else {
                self.byte(b, out);
            }
        }
    }

    /// Passes on what looked like a UEL and was not one.
    fn flush_uel(&mut self, out: &mut Vec<Event>) {
        for &b in &UEL[..std::mem::take(&mut self.uel)] {
            self.byte(b, out);
        }
    }

    /// Ends the job and the language, as a UEL or a long silence does.
    pub fn finish(&mut self, out: &mut Vec<Event>) {
        self.flush_uel(out);
        if self.in_data {
            self.end_job(out);
        } else if !self.line.is_empty() {
            self.command(out);
        }
        self.in_data = false;
        self.language = 0;
    }

    fn byte(&mut self, b: u8, out: &mut Vec<Event>) {
        const PREFIX: &[u8] = b"@PJL";
        if self.in_data {
            return self.data_byte(b, out);
        }
        if b == b'\n' {
            return self.command(out);
        }
        if self.line.is_empty() && (b.is_ascii_whitespace() || b == 0 || b == END_OF_JOB) {
            return;
        }
        if self.line.len() < MAX_LINE {
            self.line.push(b);
        }
        let n = self.line.len().min(PREFIX.len());
        if !self.line[..n].eq_ignore_ascii_case(&PREFIX[..n]) {
            self.in_data = true;
            for b in std::mem::take(&mut self.line) {
                self.data_byte(b, out);
            }
        }
    }

    fn command(&mut self, out: &mut Vec<Event>) {
        let line = std::mem::take(&mut self.line);
        let text: String = line.iter().skip(4).map(|&b| b as char).collect();
        let text = text.trim();
        if let Some(language) = enter_language(text) {
            self.in_data = true;
            self.language = language;
        }
        if !text.is_empty() {
            out.push(Event::Command(text.into()));
        }
    }

    fn data_byte(&mut self, b: u8, out: &mut Vec<Event>) {
        if self.tagged && b == QUOTE && !self.quoted {
            self.quoted = true;
            return;
        }
        let quoted = std::mem::take(&mut self.quoted);
        if b == END_OF_JOB && !quoted && matches!(self.kind(), Language::PostScript | Language::Text) {
            return self.end_job(out);
        }
        if self.data.len() >= self.max_job {
            eprintln!("printer: a job is too big and goes on in another file");
            self.language = code(self.kind());
            let tagged = self.tagged;
            self.end_job(out);
            self.tagged = tagged;
        }
        let b = if quoted { b ^ 0x40 } else { b };
        if self.blank == self.data.len() && b.is_ascii_whitespace() {
            self.blank += 1;
        }
        self.data.push(b);
        if self.data == TAGGED && !self.tagged {
            self.tagged = true;
            self.data.clear();
        }
    }

    fn end_job(&mut self, out: &mut Vec<Event>) {
        let language = self.kind();
        let data = std::mem::take(&mut self.data);
        (self.blank, self.tagged, self.quoted) = (0, false, false);
        if !data.iter().all(|b| b.is_ascii_whitespace() || *b == 0) {
            out.push(Event::Data(language, data));
        }
    }

    fn kind(&self) -> Language {
        match self.language {
            0 => guess(&self.data[self.blank..]),
            n => LANGUAGES[(n - 1) as usize % LANGUAGES.len()],
        }
    }
}

fn code(language: Language) -> u8 {
    LANGUAGES.iter().position(|l| *l == language).map_or(0, |n| n as u8 + 1)
}

fn enter_language(command: &str) -> Option<u8> {
    let upper = command.to_ascii_uppercase();
    let name = upper.strip_prefix("ENTER")?.trim_start().strip_prefix("LANGUAGE")?.trim_start().strip_prefix('=')?;
    let language = match name.trim() {
        "POSTSCRIPT" => Language::PostScript,
        "PCL" => Language::Pcl,
        "PCLXL" => Language::PclXl,
        _ => Language::Other,
    };
    Some(code(language))
}

/// The language of a job that did not say, by its first bytes that are not blank.
fn guess(data: &[u8]) -> Language {
    let head = &data[..data.len().min(256)];
    match head {
        [b'%', b'!', ..] => Language::PostScript,
        [0x1b, ..] => Language::Pcl,
        _ if head.starts_with(b") HP-PCL XL") => Language::PclXl,
        _ if head.iter().all(|&b| b >= b' ' || b.is_ascii_whitespace() || b == 0x0c) => Language::Text,
        _ => Language::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(s: &str) -> Event {
        Event::Command(s.into())
    }

    fn ps(s: &[u8]) -> Event {
        Event::Data(Language::PostScript, s.to_vec())
    }

    fn split(bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        let mut s = Splitter::default();
        s.push(bytes, &mut out);
        s.finish(&mut out);
        out
    }

    const WINDOWS: &[u8] = b"\x1b%-12345X@PJL JOB\r\n@PJL SET RESOLUTION=600\r\n@PJL ENTER LANGUAGE = POSTSCRIPT \n%!PS-Adobe-3.0\n(\x1b%-1) show\n\x04\x1b%-12345X@PJL EOJ\n\x1b%-12345X";

    #[test]
    fn a_wrapped_job_is_the_same_wherever_its_chunks_end() {
        let want = [
            command("JOB"),
            command("SET RESOLUTION=600"),
            command("ENTER LANGUAGE = POSTSCRIPT"),
            ps(b"%!PS-Adobe-3.0\n(\x1b%-1) show\n"),
            command("EOJ"),
        ];
        assert_eq!(split(WINDOWS), want);
        for size in 1..WINDOWS.len() {
            let mut s = Splitter::default();
            let mut out = Vec::new();
            WINDOWS.chunks(size).for_each(|c| s.push(c, &mut out));
            assert_eq!(out, want, "chunks of {size}");
            assert!(!s.pending());
        }
    }

    #[test]
    fn an_end_of_job_character_splits_postscript_and_not_binary_pcl() {
        assert_eq!(split(b"\x04%!PS\none\n\x04%!PS\ntwo\n"), [ps(b"%!PS\none\n"), ps(b"%!PS\ntwo\n")]);
        assert_eq!(split(b"\x1bE\x04\x05\x1bE"), [Event::Data(Language::Pcl, b"\x1bE\x04\x05\x1bE".to_vec())]);
    }

    #[test]
    fn a_job_without_a_wrapper_is_recognized_by_its_start() {
        for (data, language) in [
            (&b"%!PS\n"[..], Language::PostScript),
            (b"\x1bE\x1b&l0O", Language::Pcl),
            (b") HP-PCL XL;2;0\n\xd1", Language::PclXl),
            (b"hello\r\n\x0c", Language::Text),
            (b"\x02\x80\xff", Language::Other),
        ] {
            assert_eq!(split(data), [Event::Data(language, data.to_vec())]);
        }
        assert_eq!(split(b"\x1b%-12345X@PJL ENTER LANGUAGE=PCLXL\n\xd1\x04"), [command("ENTER LANGUAGE=PCLXL"), Event::Data(Language::PclXl, b"\xd1\x04".to_vec())]);
    }

    #[test]
    fn nothing_but_space_is_not_a_job() {
        assert_eq!(split(b"\r\n\x04\x04\x1b%-12345X\x1b%-12345X\0\0"), []);
        assert_eq!(split(b"\x1b%-12345X@PJL ENTER LANGUAGE=POSTSCRIPT\n\r\n\x04"), [command("ENTER LANGUAGE=POSTSCRIPT")]);
    }

    #[test]
    fn the_tagged_protocol_is_unquoted() {
        assert_eq!(split(b"\x01M%!PS\n\x01\x44\x01\x41\x04%!PS\n\x01"), [ps(b"%!PS\n\x04\x01"), ps(b"%!PS\n\x01")]);
    }

    #[test]
    fn a_job_that_never_ends_goes_on_in_another_one() {
        let mut s = Splitter::with_limit(8);
        let mut out = Vec::new();
        s.push(b"%!PSdata, more data", &mut out);
        s.finish(&mut out);
        assert_eq!(out, [ps(b"%!PSdata"), ps(b", more d"), ps(b"ata")]);
    }

    #[test]
    fn blank_lines_before_a_job_do_not_hide_its_language() {
        assert_eq!(split(b"\n\n %!PS\n\x04\r\n%!PS\n"), [ps(b"%!PS\n"), ps(b"\r\n%!PS\n")]);
    }

    #[test]
    fn an_endless_command_line_stops_growing() {
        let mut s = Splitter::default();
        let mut out = Vec::new();
        s.push(b"@PJL ", &mut out);
        s.push(&[b'x'; 5000], &mut out);
        s.push(b"\n@PJL ECHO ok\n", &mut out);
        let [Event::Command(long), next] = &out[..] else { panic!("{out:?}") };
        assert!(long.len() <= MAX_LINE);
        assert_eq!(next, &command("ECHO ok"));
    }
}
