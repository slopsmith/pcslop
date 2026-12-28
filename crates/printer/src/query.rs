//! Answers to PostScript query jobs, by the comments of Adobe's Document
//! Structuring Conventions 3.0 (5001), chapter 8. The code in them never runs.

use crate::Model;

/// A query job is short, and so are the answers to it.
const MAX_JOB: usize = 1 << 20;
const MAX_ANSWERS: usize = 32 << 10;

pub fn is_query(data: &[u8]) -> bool {
    if data.len() > MAX_JOB {
        return false;
    }
    let first = data.split(|&b| b == b'\n' || b == b'\r').next().unwrap_or_default();
    first.starts_with(b"%!PS-Adobe-") && first.windows(5).any(|w| w == b"Query")
}

/// One answer for each query. An unknown one gets the default that its last comment names.
pub fn answers(model: &Model, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let mut out = String::new();
    let mut what = "";
    for line in text.split(['\r', '\n']) {
        if out.len() > MAX_ANSWERS {
            break;
        }
        if let Some(q) = line.strip_prefix("%%?Begin") {
            what = q.trim();
        } else if let Some(end) = line.strip_prefix("%%?End") {
            let default = end.split_once(':').map_or("Unknown", |(_, d)| d.trim());
            let what = std::mem::take(&mut what);
            let known = match what.split(':').next().unwrap_or_default() {
                "PrinterQuery" => Some(format!("%%?BeginPrinterQuery\r\nrevision: {}\r\nversion: {}\r\nproduct: {}\r\n%%?EndPrinterQuery", model.revision, model.version, model.product)),
                "FeatureQuery" => feature(model, what),
                _ => None,
            };
            out += &known.unwrap_or_else(|| {
                eprintln!("printer: the guest asks for PostScript {what:?}; the answer is {default:?}");
                default.into()
            });
            out += "\r\n";
        }
    }
    out + "\x04"
}

fn feature(model: &Model, what: &str) -> Option<String> {
    let name = what.split_once(':')?.1.trim().trim_start_matches("*?").trim_start_matches('*');
    match name {
        "LanguageLevel" => Some("3".into()),
        "PSVersion" => Some(format!("({}) {}", model.version, model.revision)),
        "Product" => Some(format!("({})", model.product)),
        "ColorDevice" => Some("True".into()),
        "TTRasterizer" => Some("Type42".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::COLOR_LASERJET_4550 as MODEL;

    #[test]
    fn every_query_gets_one_line_and_unknown_ones_their_default() {
        let job = b"%!PS-Adobe-3.0 Query\n%%?BeginFeatureQuery: *LanguageLevel\nlanguagelevel ==\n%%?EndFeatureQuery: 1\r\n%%?BeginFontListQuery\n%%?EndFontListQuery: *\n%%?BeginQuery: Spooler\n%%?EndQuery\n%%EOF\n";
        assert!(is_query(job));
        assert_eq!(answers(&MODEL, job), "3\r\n*\r\nUnknown\r\n\x04");
    }

    #[test]
    fn endless_queries_end_all_the_same() {
        let mut job = b"%!PS-Adobe-3.0 Query\n%%?BeginPrinterQuery\n".to_vec();
        job.extend(b"%%?BeginPrinterQuery\n%%?End\n".repeat(10_000));
        let answers = answers(&MODEL, &job);
        assert!(answers.len() < 2 * MAX_ANSWERS && answers.ends_with('\x04'));
    }

    #[test]
    fn a_document_is_not_a_query() {
        assert!(!is_query(b"%!PS-Adobe-3.0\n%%Title: Query\n"));
        assert!(!is_query(b""));
    }
}
