//! `--nic`, in the syntax of QEMU's `-nic`: a network type, its options, and
//! the card's `model=` and `mac=`.

use pc::nic::Model;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
pub enum Network {
    User(net::user::UserNet),
    Mcast(net::mcast::McastNet),
    /// No cable.
    Unplugged,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NicSpec {
    pub model: Model,
    pub mac: [u8; 6],
    pub network: Network,
}

pub const USAGE: &str = "user[,hostfwd=...] | socket,mcast=ADDR:PORT[,localaddr=ADDR] | none, then [,model=rtl8139|ne2k_pci|yukon2|nvnet][,mac=XX:XX:XX:XX:XX:XX]";

/// Checks a `--nic` value.
pub fn parse(spec: &str) -> Result<String, String> {
    let mut parts = spec.split(',');
    let kind = parts.next().unwrap_or_default();
    let mut rest = Vec::new();
    for opt in parts {
        match opt.split_once('=') {
            Some(("model", m)) => drop(Model::parse(m)?),
            Some(("mac", m)) => drop(parse_mac(m)?),
            _ => rest.push(opt),
        }
    }
    match kind {
        "none" if spec == "none" => {}
        "user" => drop(net::user::UserNet::from_opts(rest)?),
        "socket" => {
            net::mcast::McastNet::from_opts(rest)?;
        }
        _ => return Err(format!("unknown network {spec:?}; expected {USAGE}")),
    }
    Ok(spec.into())
}

/// The card that a checked `--nic` value describes, as in a machine file.
/// It is `own` unless the value names a model.
pub fn to_json(spec: &str, own: &str) -> Option<Value> {
    let kind = spec.split(',').next().filter(|k| *k != "none")?;
    let options = || spec.split(',').filter_map(|o| o.split_once('='));
    let option = |name| options().rfind(|o| o.0 == name).map(|o| o.1);
    let mut card = json!({ "card": option("model").unwrap_or(own).replace('_', "-") });
    if let Some(mac) = option("mac") {
        card["mac"] = mac.into();
    }
    if kind == "user" {
        card["network"] = json!({ "type": "user" });
        let forward: Vec<_> = options().filter(|o| o.0 == "hostfwd").map(|o| o.1).collect();
        if !forward.is_empty() {
            card["network"]["forward"] = json!(forward);
        }
    } else {
        card["network"] = json!({ "type": "hub", "group": option("mcast") });
        if let Some(local) = option("localaddr") {
            card["network"]["localAddress"] = local.into();
        }
    }
    Some(card)
}

pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let bad = || format!("mac {s:?} is not six hex bytes XX:XX:XX:XX:XX:XX");
    let mut mac = [0u8; 6];
    let mut bytes = s.split(':');
    for b in &mut mac {
        *b = u8::from_str_radix(bytes.next().ok_or_else(bad)?, 16).map_err(|_| bad())?;
    }
    if bytes.next().is_some() {
        return Err(bad());
    }
    if mac[0] & 1 != 0 {
        return Err(format!("mac {s} is a multicast address"));
    }
    Ok(mac)
}

/// QEMU's default address with the number of the card's slot added, as QEMU
/// gives each of several cards.
pub fn default_mac(slot: usize) -> [u8; 6] {
    let mut mac = net::DEFAULT_MAC;
    mac[5] = mac[5].wrapping_add(slot as u8);
    mac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_become_the_card_of_a_machine_file() {
        for (spec, card) in [
            ("user", json!({ "card": "rtl8139", "network": { "type": "user" } })),
            (
                "user,model=ne2k_pci,hostfwd=tcp::2222-:22,hostfwd=udp::53-:53,mac=52:54:00:aa:bb:cc",
                json!({
                    "card": "ne2k-pci",
                    "mac": "52:54:00:aa:bb:cc",
                    "network": { "type": "user", "forward": ["tcp::2222-:22", "udp::53-:53"] },
                }),
            ),
            (
                "socket,mcast=230.0.0.1:1234,localaddr=10.0.0.1",
                json!({ "card": "rtl8139", "network": { "type": "hub", "group": "230.0.0.1:1234", "localAddress": "10.0.0.1" } }),
            ),
        ] {
            assert_eq!(to_json(&parse(spec).unwrap(), "rtl8139"), Some(card));
        }
        assert_eq!(to_json("none", "rtl8139"), None);
    }

    #[test]
    fn wrong_options_are_refused() {
        for bad in ["tap", "none,model=rtl8139", "user,model=e1000", "user,mac=01:00:00:00:00:00", "user,mac=52:54:00:12:34", "socket"] {
            assert!(parse(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn default_macs_count_up() {
        assert_eq!(default_mac(0), net::DEFAULT_MAC);
        assert_eq!(default_mac(2)[5], 0x58);
    }
}
