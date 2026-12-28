//! A LaserJet: what its firmware does between the connector and the paper.

use std::collections::VecDeque;

use parallel::{Peripheral, Status};
use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::splitter::{Event, Splitter};
use crate::{Job, Language, Model, Output, pjl, query};

/// A job that stops for this long is over. Printers wait less, but a guest may be slow.
const IDLE_NS: u64 = 60_000_000_000;
/// The most that one tick adds to the silence, since the clock runs on while the machine is paused.
const MAX_TICK_NS: u64 = 1_000_000_000;
const MAX_REPLIES: usize = 64 << 10;

#[derive(Default, Snap)]
struct State {
    splitter: Splitter,
    replies: VecDeque<u8>,
    wanted: pjl::Wanted,
    /// From `@PJL JOB`.
    name: Option<String>,
    /// Printed since the printer was made.
    pages: u32,
    fresh: bool,
}

pub struct LaserJet {
    model: &'static Model,
    output: Box<dyn Output>,
    st: State,
    last_tick: Option<u64>,
    silence: u64,
}

impl LaserJet {
    pub fn new(model: &'static Model, output: Box<dyn Output>) -> LaserJet {
        LaserJet { model, output, st: State::default(), last_tick: None, silence: 0 }
    }

    fn send(&mut self, reply: &str) {
        if self.st.replies.len() + reply.len() > MAX_REPLIES {
            self.st.replies.clear();
        }
        self.st.replies.extend(reply.bytes());
    }

    fn handle(&mut self, events: Vec<Event>) {
        for e in events {
            match e {
                Event::Command(c) => self.command(&c),
                Event::Data(language, data) => self.job(language, data),
            }
        }
    }

    fn command(&mut self, command: &str) {
        match command.split_whitespace().next().unwrap_or_default().to_ascii_uppercase().as_str() {
            "JOB" => {
                self.st.name = pjl::name(command);
                let started = pjl::job_started(&self.st.wanted, self.st.name.as_deref().unwrap_or_default());
                self.send(&started.unwrap_or_default());
            }
            "EOJ" => {
                let name = pjl::name(command).or(self.st.name.take()).unwrap_or_default();
                self.st.name = None;
                let ended = pjl::job_ended(&self.st.wanted, &name, self.st.pages);
                self.send(&ended.unwrap_or_default());
            }
            _ => {
                let reply = pjl::reply(self.model, &mut self.st.wanted, self.st.pages, command);
                self.send(&reply.unwrap_or_default());
            }
        }
    }

    fn job(&mut self, language: Language, data: Vec<u8>) {
        if language == Language::PostScript && query::is_query(&data) {
            let answers = query::answers(self.model, &data);
            return self.send(&answers);
        }
        let named = self.st.name.clone().filter(|n| !n.trim().is_empty());
        let title = named.or_else(|| (language == Language::PostScript).then(|| comment_title(&data)).flatten());
        if language == Language::PostScript {
            self.st.pages += lines(&data).filter(|l| l.starts_with(b"%%Page:")).count() as u32;
        }
        self.output.print(Job { title: title.unwrap_or_default(), language, data });
    }

    fn finish(&mut self) {
        let mut events = Vec::new();
        self.st.splitter.finish(&mut events);
        self.handle(events);
    }
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&b| b == b'\n' || b == b'\r')
}

/// The `%%Title:` in the header of a PostScript document.
fn comment_title(data: &[u8]) -> Option<String> {
    let header = &data[..data.len().min(4096)];
    let title = lines(header).find_map(|l| l.strip_prefix(b"%%Title:"))?;
    let title: String = title.iter().map(|&b| b as char).collect();
    let title = title.trim();
    Some(title.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(title).into())
}

impl Peripheral for LaserJet {
    fn write(&mut self, data: &[u8]) -> usize {
        if self.output.busy() {
            return 0;
        }
        self.st.fresh = true;
        let mut events = Vec::new();
        self.st.splitter.push(data, &mut events);
        self.handle(events);
        data.len()
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.st.replies.len());
        for (to, from) in buf.iter_mut().zip(self.st.replies.drain(..n)) {
            *to = from;
        }
        n
    }

    fn has_data(&self) -> bool {
        !self.st.replies.is_empty()
    }

    fn status(&self) -> Status {
        Status { paper_out: false, selected: true, error: false, busy: self.output.busy() }
    }

    fn device_id(&self) -> &str {
        self.model.device_id
    }

    fn reset(&mut self) {
        self.finish();
        let pages = self.st.pages;
        self.st = State { pages, ..State::default() };
    }

    fn tick(&mut self, now_ns: u64) {
        let passed = now_ns.saturating_sub(self.last_tick.replace(now_ns).unwrap_or(now_ns)).min(MAX_TICK_NS);
        if std::mem::take(&mut self.st.fresh) || self.output.busy() {
            self.silence = 0;
        } else if self.st.splitter.pending() {
            self.silence += passed;
            if self.silence >= IDLE_NS {
                self.finish();
            }
        }
    }

    fn schema(&self) -> u64 {
        snapshot::mix(State::SCHEMA, &[snapshot::fnv(self.model.id.as_bytes())])
    }

    fn save(&self, w: &mut Writer) {
        w.put(&self.st);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.finish();
        self.silence = 0;
        r.get(&mut self.st)?;
        if !self.st.splitter.valid() {
            self.st = State::default();
            return Err(Error::new("the printer's state in the snapshot is broken"));
        }
        Ok(())
    }
}

impl Drop for LaserJet {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::COLOR_LASERJET_4550;

    #[derive(Clone, Default)]
    struct Tray {
        jobs: Arc<Mutex<Vec<Job>>>,
        busy: Arc<Mutex<bool>>,
    }

    impl Output for Tray {
        fn print(&mut self, job: Job) {
            self.jobs.lock().unwrap().push(job);
        }
        fn busy(&self) -> bool {
            *self.busy.lock().unwrap()
        }
    }

    impl Tray {
        fn printer(&self) -> LaserJet {
            LaserJet::new(&COLOR_LASERJET_4550, Box::new(self.clone()))
        }
        fn titles(&self) -> Vec<String> {
            self.jobs.lock().unwrap().iter().map(|j| j.title.clone()).collect()
        }
    }

    fn answer(p: &mut LaserJet) -> String {
        let mut out = Vec::new();
        let mut buf = [0; 7];
        while p.has_data() {
            let n = p.read(&mut buf);
            out.extend(&buf[..n]);
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_device_id_leads_windows_xp_to_its_postscript_driver() {
        let p = Tray::default().printer();
        let id = p.device_id();
        // Windows compares only the first letters of a key, and the last field counts.
        let windows = |key| id.split(';').rfind(|f| f.starts_with(key)).and_then(|f| f.split_once(':')).unwrap().1;
        assert_eq!((windows("MFG"), windows("MDL")), ("HP", "Color_LaserJet_4550_PS"));
        assert!(id.contains("MFG:Hewlett-Packard;") && id.contains("MDL:HP Color LaserJet 4550;"));
    }

    #[test]
    fn questions_are_answered_while_nothing_is_printed() {
        let tray = Tray::default();
        let mut p = tray.printer();
        p.write(b"\x1b%-12345X@PJL INFO ID\r\n@PJL ECHO x\r\n\x1b%-12345X");
        assert_eq!(answer(&mut p), "@PJL INFO ID\r\n\"HP Color LaserJet 4550 \"\r\n\x0c@PJL ECHO x\r\n\x0c");
        p.write(b"%!PS-Adobe-3.0 Query\n%%?BeginFeatureQuery: *?Resolution\n%%?EndFeatureQuery: 600dpi\n\x04");
        assert_eq!(answer(&mut p), "600dpi\r\n\x04");
        assert!(tray.jobs.lock().unwrap().is_empty());
    }

    #[test]
    fn answers_that_nobody_reads_do_not_pile_up() {
        let mut p = Tray::default().printer();
        for _ in 0..10_000 {
            p.write(b"@PJL INFO STATUS\n");
        }
        assert!(answer(&mut p).len() <= MAX_REPLIES);
    }

    #[test]
    fn a_job_takes_its_title_from_pjl_or_its_header() {
        let tray = Tray::default();
        let mut p = tray.printer();
        p.write(b"\x1b%-12345X@PJL JOB NAME=\"Letter\"\n@PJL ENTER LANGUAGE=POSTSCRIPT\n%!PS\n%%Title: x\n\x1b%-12345X@PJL EOJ\n\x1b%-12345X");
        p.write(b"%!PS\n%%Title: (Test Page)\r\n\x04%!PS\n\x04");
        assert_eq!(tray.titles(), ["Letter", "Test Page", ""]);
    }

    #[test]
    fn a_job_with_no_end_comes_out_after_a_minute_of_silence() {
        let tray = Tray::default();
        let mut p = tray.printer();
        let mut seconds = 0..;
        let mut wait = |p: &mut LaserJet, n| seconds.by_ref().take(n).for_each(|s: u64| p.tick(s * 1_000_000_000));
        p.write(b"%!PS\n%%Title: a\n");
        wait(&mut p, 50);
        p.write(b"more\n");
        wait(&mut p, 50);
        assert!(tray.titles().is_empty(), "it was still coming in");
        wait(&mut p, 11);
        assert_eq!(tray.titles(), ["a"]);
        wait(&mut p, 100);
        assert_eq!(tray.titles().len(), 1);
    }

    #[test]
    fn a_pause_of_the_machine_does_not_cut_a_job() {
        let tray = Tray::default();
        let mut p = tray.printer();
        p.write(b"%!PS\n");
        p.tick(1);
        p.tick(100 * IDLE_NS);
        assert!(tray.titles().is_empty());
    }

    #[test]
    fn loading_a_state_keeps_the_job_that_was_under_way() {
        let tray = Tray::default();
        let mut w = Writer::new();
        tray.printer().save(&mut w);
        let mut p = tray.printer();
        p.write(b"%!PS\n%%Title: a\n");
        p.load(&mut Reader::new(&w.buf)).unwrap();
        assert_eq!(tray.titles(), ["a"]);
    }

    #[test]
    fn a_busy_output_makes_the_printer_busy() {
        let tray = Tray::default();
        let mut p = tray.printer();
        *tray.busy.lock().unwrap() = true;
        assert_eq!((p.write(b"%!PS"), p.status().busy), (0, true));
        *tray.busy.lock().unwrap() = false;
        assert_eq!((p.write(b"%!PS"), p.status().busy), (4, false));
    }

    #[test]
    fn neither_a_reset_nor_turning_off_loses_a_job() {
        let tray = Tray::default();
        let mut p = tray.printer();
        p.write(b"%!PS\n%%Title: a\n");
        p.reset();
        p.write(b"%!PS\n%%Title: b\n");
        drop(p);
        assert_eq!(tray.titles(), ["a", "b"]);
    }

    #[test]
    fn a_save_state_carries_a_job_that_is_under_way() {
        let mut p = Tray::default().printer();
        p.write(b"\x1b%-12345X@PJL JOB NAME=\"Half\"\n@PJL INFO ID\n@PJL ENTER LANGUAGE=POSTSCRIPT\n%!PS\none\x1b%-");
        let mut w = Writer::new();
        p.save(&mut w);
        let tray = Tray::default();
        let mut copy = tray.printer();
        copy.load(&mut Reader::new(&w.buf)).unwrap();
        copy.write(b"12345X");
        assert_eq!(answer(&mut copy), "@PJL INFO ID\r\n\"HP Color LaserJet 4550 \"\r\n\x0c");
        let job = Job { title: "Half".into(), language: Language::PostScript, data: b"%!PS\none".to_vec() };
        assert_eq!(*tray.jobs.lock().unwrap(), [job]);
    }
}
