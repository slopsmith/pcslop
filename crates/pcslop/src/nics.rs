//! `--nic`, in the syntax of QEMU's `-nic`: a network type, its options, and
//! the card's `model=` and `mac=`.

use pc::nic::Model;

#[derive(Clone, Debug, PartialEq)]
pub enum Network {
    User(net::user::UserNet),
    Mcast(net::mcast::McastNet),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NicSpec {
    pub model: Model,
    pub mac: Option<[u8; 6]>,
    pub network: Network,
}

/// What `--nic` asked for: a card, or `none` to leave out the default one.
#[derive(Clone, Debug, PartialEq)]
pub enum NicArg {
    Card(NicSpec),
    None,
}

pub const USAGE: &str = "user[,hostfwd=...] | socket,mcast=ADDR:PORT[,localaddr=ADDR] | none, then [,model=rtl8139|ne2k_pci][,mac=XX:XX:XX:XX:XX:XX]";

pub fn parse(spec: &str) -> Result<NicArg, String> {
    let mut parts = spec.split(',');
    let kind = parts.next().unwrap_or_default();
    let mut model = Model::default();
    let mut mac = None;
    let mut rest = Vec::new();
    for opt in parts {
        match opt.split_once('=') {
            Some(("model", m)) => model = Model::parse(m)?,
            Some(("mac", m)) => mac = Some(parse_mac(m)?),
            _ => rest.push(opt),
        }
    }
    let network = match kind {
        "none" if spec == "none" => return Ok(NicArg::None),
        "user" => Network::User(net::user::UserNet::from_opts(rest)?),
        "socket" => Network::Mcast(net::mcast::McastNet::from_opts(rest)?),
        _ => return Err(format!("unknown network {spec:?}; expected {USAGE}")),
    };
    Ok(NicArg::Card(NicSpec { model, mac, network }))
}

fn parse_mac(s: &str) -> Result<[u8; 6], String> {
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

/// The card's own address, or QEMU's default with the card's index added,
/// as QEMU gives each of several cards.
pub fn mac_for(spec: &NicSpec, index: usize) -> [u8; 6] {
    spec.mac.unwrap_or_else(|| {
        let mut mac = net::DEFAULT_MAC;
        mac[5] = mac[5].wrapping_add(index as u8);
        mac
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_with_forwards_and_card_options() {
        let NicArg::Card(n) = parse("user,model=rtl8139,hostfwd=tcp::2222-:22,mac=52:54:00:aa:bb:cc").unwrap() else { panic!() };
        assert_eq!(n.model, Model::Rtl8139);
        assert_eq!(n.mac, Some([0x52, 0x54, 0, 0xaa, 0xbb, 0xcc]));
        let Network::User(u) = n.network else { panic!() };
        assert_eq!(u.hostfwd.len(), 1);
    }

    #[test]
    fn socket_mcast() {
        let NicArg::Card(n) = parse("socket,mcast=230.0.0.1:1234").unwrap() else { panic!() };
        assert_eq!(n.network, Network::Mcast(net::mcast::McastNet { group: net::mcast::DEFAULT_GROUP, localaddr: None }));
    }

    #[test]
    fn none_and_errors() {
        assert_eq!(parse("none"), Ok(NicArg::None));
        for bad in ["tap", "none,model=rtl8139", "user,model=e1000", "user,mac=01:00:00:00:00:00", "user,mac=52:54:00:12:34", "socket"] {
            assert!(parse(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn default_macs_count_up() {
        let NicArg::Card(n) = parse("user").unwrap() else { panic!() };
        assert_eq!(mac_for(&n, 0), net::DEFAULT_MAC);
        assert_eq!(mac_for(&n, 2)[5], 0x58);
    }
}
