//! `--machine FILE`: a TOML file whose keys are pcslop's long options. The
//! command line overrides it, and relative file paths start at its directory.

use std::ffi::OsString;
use std::path::Path;

/// Options whose value is a host file or folder.
const PATH_OPTIONS: &[&str] = &["bios", "vgabios", "vga-rom", "gpu-trace", "cdrom", "hda", "hdb", "fda", "fdb", "script", "audio-wav", "load", "roms", "nvram"];

/// The command line with the options of any `--machine FILE` put in front.
pub fn expand(args: Vec<OsString>, cmd: &clap::Command) -> Result<Vec<OsString>, String> {
    let Some(at) = args.iter().position(|a| a == "--machine" || a.to_string_lossy().starts_with("--machine=")) else {
        return Ok(args);
    };
    let mut args = args;
    let flag = args.remove(at).to_string_lossy().into_owned();
    let path = match flag.strip_prefix("--machine=") {
        Some(p) => p.to_string(),
        None if at < args.len() => args.remove(at).to_string_lossy().into_owned(),
        None => return Err("--machine needs a FILE".into()),
    };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let given: Vec<String> =
        args.iter().filter_map(|a| a.to_str()?.strip_prefix("--").map(|f| f.split('=').next().unwrap_or(f).to_string())).collect();
    let base = Path::new(&path).parent().unwrap_or(Path::new("."));
    let from_file = options(&text, base, cmd, &given).map_err(|e| format!("{path}: {e}"))?;
    let mut out = vec![args.remove(0)];
    out.extend(from_file.into_iter().map(OsString::from));
    out.extend(args);
    Ok(out)
}

fn options(text: &str, base: &Path, cmd: &clap::Command, given: &[String]) -> Result<Vec<String>, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let mut out = Vec::new();
    for (key, value) in table {
        let name = key.replace('_', "-");
        let arg = cmd
            .get_arguments()
            .find(|a| a.get_long() == Some(name.as_str()) || a.get_all_aliases().is_some_and(|al| al.contains(&name.as_str())))
            .filter(|a| !a.is_hide_set() || name == "net")
            .ok_or_else(|| format!("unknown option {key:?}"))?;
        if name == "machine" {
            return Err("a machine file cannot name another".into());
        }
        let long = arg.get_long().unwrap_or(&name).to_string();
        if given.iter().any(|g| *g == long || arg.get_all_aliases().is_some_and(|al| al.contains(&g.as_str()))) {
            continue;
        }
        let takes_value = arg.get_num_args().is_some_and(|n| n.takes_values());
        let values = match value {
            toml::Value::Array(items) => items,
            v => vec![v],
        };
        for v in values {
            let text = match v {
                toml::Value::Boolean(b) if !takes_value => {
                    if b {
                        out.push(format!("--{long}"));
                    }
                    continue;
                }
                toml::Value::String(s) => s,
                toml::Value::Integer(i) => i.to_string(),
                toml::Value::Float(f) => f.to_string(),
                toml::Value::Datetime(d) => d.to_string(),
                other => return Err(format!("{key} = {} is not a string, number, date or true/false", other.type_str())),
            };
            let text = if PATH_OPTIONS.contains(&long.as_str()) && !text.is_empty() && Path::new(&text).is_relative() {
                base.join(&text).to_string_lossy().into_owned()
            } else {
                text
            };
            out.push(format!("--{long}"));
            out.push(text);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd() -> clap::Command {
        clap::Command::new("t")
            .arg(clap::Arg::new("bios").long("bios"))
            .arg(clap::Arg::new("hda").long("hda"))
            .arg(clap::Arg::new("ram").long("ram"))
            .arg(clap::Arg::new("headless").long("headless").action(clap::ArgAction::SetTrue))
            .arg(clap::Arg::new("nic").long("nic").alias("net").action(clap::ArgAction::Append))
            .arg(clap::Arg::new("machine").long("machine"))
    }

    fn opts(text: &str, given: &[&str]) -> Result<Vec<String>, String> {
        let given: Vec<String> = given.iter().map(|s| s.to_string()).collect();
        options(text, Path::new("/vms/xp"), &cmd(), &given)
    }

    #[test]
    fn keys_become_options_and_paths_resolve_against_the_file() {
        let got =
            opts("bios = \"/fw/bios.bin\"\nhda = \"xp.img\"\nram = 512\nheadless = true\nnic = [\"user\", \"socket,mcast=230.0.0.1:1234\"]\n", &[])
                .unwrap();
        let want = [
            "--bios",
            "/fw/bios.bin",
            "--hda",
            "/vms/xp/xp.img",
            "--headless",
            "--nic",
            "user",
            "--nic",
            "socket,mcast=230.0.0.1:1234",
            "--ram",
            "512",
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn the_command_line_wins_and_false_switches_vanish() {
        let got = opts("hda = \"xp.img\"\nheadless = false\nnic = [\"user\"]\n", &["hda", "net"]).unwrap();
        assert_eq!(got, Vec::<String>::new());
    }

    #[test]
    fn unknown_keys_and_nesting_are_refused() {
        assert!(opts("hdc = \"x\"", &[]).is_err());
        assert!(opts("machine = \"other.toml\"", &[]).is_err());
        assert!(opts("[disk]\nhda = \"x\"", &[]).is_err());
    }
}
