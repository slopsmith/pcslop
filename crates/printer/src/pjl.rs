//! Answers to PJL commands, in the form of HP's Printer Job Language Technical
//! Reference Manual (5021-0380).

use crate::Model;

/// Unsolicited status that the host asked for.
#[derive(Default, snapshot::Snap)]
pub struct Wanted {
    device: bool,
    job: bool,
}

const READY: &str = "CODE=10001\r\nDISPLAY=\"READY\"\r\nONLINE=TRUE\r\n";

fn answer(command: &str, lines: &str) -> String {
    format!("@PJL {command}\r\n{lines}\x0c")
}

pub fn job_started(wanted: &Wanted, name: &str) -> Option<String> {
    wanted.job.then(|| answer("USTATUS JOB", &format!("START\r\nNAME=\"{name}\"\r\n")))
}

pub fn job_ended(wanted: &Wanted, name: &str, pages: u32) -> Option<String> {
    wanted.job.then(|| answer("USTATUS JOB", &format!("END\r\nNAME=\"{name}\"\r\nPAGES={pages}\r\n")))
}

/// The text of `NAME = "..."` in a command.
pub fn name(command: &str) -> Option<String> {
    let at = command.to_ascii_uppercase().find("NAME")?;
    let value = command[at + 4..].trim_start().strip_prefix('=')?.trim_start().strip_prefix('"')?;
    Some(value.split('"').next()?.to_string())
}

/// What the printer sends back for `command`, if it is a question.
pub fn reply(model: &Model, wanted: &mut Wanted, pages: u32, command: &str) -> Option<String> {
    let upper = command.to_ascii_uppercase();
    let mut words = upper.split(|c: char| c.is_whitespace() || c == '=').filter(|w| !w.is_empty());
    match words.next()? {
        "ECHO" => Some(answer(command, "")),
        "INFO" => {
            let lines = match words.next().unwrap_or_default() {
                "ID" => format!("\"{}\"\r\n", model.pjl_id),
                "STATUS" => READY.into(),
                "PAGECOUNT" => format!("PAGECOUNT={pages}\r\n"),
                "MEMORY" => format!("TOTAL={}\r\nLARGEST={}\r\n", model.memory, model.memory / 2),
                "CONFIG" => format!("MEMORY={}\r\nLANGUAGES [3 ENUMERATED]\r\n\tPCL\r\n\tPCLXL\r\n\tPOSTSCRIPT\r\n", model.memory),
                _ => unknown(command),
            };
            Some(answer(command, &lines))
        }
        "INQUIRE" | "DINQUIRE" => Some(answer(command, &unknown(command))),
        "USTATUS" => {
            let (kind, value) = (words.next().unwrap_or_default(), words.next().unwrap_or("OFF"));
            let on = value != "OFF";
            match kind {
                "DEVICE" => {
                    wanted.device = on;
                    return on.then(|| answer("USTATUS DEVICE", READY));
                }
                "JOB" => wanted.job = on,
                _ => {}
            }
            None
        }
        "USTATUSOFF" => {
            *wanted = Wanted::default();
            None
        }
        // The disk of the printer, which this one does not have.
        "FSDIRLIST" | "FSQUERY" | "FSUPLOAD" => Some(answer(command, "FILEERROR=3\r\n")),
        "DMINFO" => Some(answer(command, &unknown(command))),
        _ => None,
    }
}

fn unknown(command: &str) -> String {
    eprintln!("printer: the guest asks for PJL {command:?}, which has no answer yet");
    "\"?\"\r\n".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::COLOR_LASERJET_4550 as MODEL;

    fn ask(command: &str) -> Option<String> {
        reply(&MODEL, &mut Wanted::default(), 7, command)
    }

    #[test]
    fn questions_are_answered_under_their_own_name() {
        assert_eq!(ask("INFO ID").unwrap(), "@PJL INFO ID\r\n\"HP Color LaserJet 4550 \"\r\n\x0c");
        assert_eq!(ask("info status").unwrap(), "@PJL info status\r\nCODE=10001\r\nDISPLAY=\"READY\"\r\nONLINE=TRUE\r\n\x0c");
        assert_eq!(ask("INFO PAGECOUNT").unwrap(), "@PJL INFO PAGECOUNT\r\nPAGECOUNT=7\r\n\x0c");
        assert_eq!(ask("ECHO 12:30 hello").unwrap(), "@PJL ECHO 12:30 hello\r\n\x0c");
    }

    #[test]
    fn unknown_questions_get_an_answer_too() {
        for q in ["INFO FILESYS", "INFO", "INQUIRE RET", "DINQUIRE LPARM:PCL SYMSET"] {
            assert_eq!(ask(q).unwrap(), format!("@PJL {q}\r\n\"?\"\r\n\x0c"));
        }
    }

    #[test]
    fn questions_about_a_disk_get_an_error() {
        assert_eq!(ask("FSQUERY NAME=\"0:\\\\x\"").unwrap(), "@PJL FSQUERY NAME=\"0:\\\\x\"\r\nFILEERROR=3\r\n\x0c");
    }

    #[test]
    fn settings_get_none() {
        for c in ["", "SET RESOLUTION=600", "JOB NAME=\"x\"", "EOJ", "COMMENT INFO ID"] {
            assert_eq!(ask(c), None, "{c}");
        }
    }

    #[test]
    fn status_comes_unasked_only_after_the_host_wants_it() {
        let mut w = Wanted::default();
        assert_eq!(job_ended(&w, "x", 1), None);
        assert_eq!(reply(&MODEL, &mut w, 0, "USTATUS JOB = ON"), None);
        assert_eq!(job_ended(&w, "x", 1).unwrap(), "@PJL USTATUS JOB\r\nEND\r\nNAME=\"x\"\r\nPAGES=1\r\n\x0c");
        assert!(reply(&MODEL, &mut w, 0, "USTATUS DEVICE = VERBOSE").unwrap().starts_with("@PJL USTATUS DEVICE\r\nCODE=10001"));
        reply(&MODEL, &mut w, 0, "USTATUSOFF");
        assert_eq!(job_started(&w, "x"), None);
    }

    #[test]
    fn a_job_name_comes_out_of_its_quotes() {
        assert_eq!(name("JOB NAME = \"My letter\" DISPLAY=\"x\"").unwrap(), "My letter");
        assert_eq!(name("JOB name=\"cut"), Some("cut".into()));
        assert_eq!(name("JOB"), None);
    }
}
