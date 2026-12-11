//! Encoding of names and addresses in the DHT.
//!
//! - **Key:** the application key `kira-dns:<fqdn>`, where `<fqdn>` is the lowercase name
//!   without a trailing dot. The DHT module maps it to a key ID with SHAKE-256
//!   (ADR-0004), the same ID kirad's former resolver used.
//! - **Entry:** a dictionary with one pair per node registering the name: the identifier
//!   is the NodeID of the node (hexadecimal), so every node owns its pair (APP-1).
//! - **Value:** one byte with the record type followed by the record data.
//!   Currently only [VALUE_TYPE_AAAA] followed by the 16 bytes of the address exists.
//!   Values of unknown types or with a wrong length are ignored.

use std::net::Ipv6Addr;

use derive_more::{
    Display,
    Error,
};

/// Prefix of the application key of a name.
const KEY_PREFIX: &str = "kira-dns:";

/// Type of a value holding an IPv6 address (AAAA record).
pub const VALUE_TYPE_AAAA: u8 = 0x01;

/// Returns the application key of the DHT of a fully qualified name.
///
/// The name is expected in lowercase without a trailing dot, e.g. `k11.kira.internal`.
pub fn dht_key(fqdn: &str) -> String {
    format!("{KEY_PREFIX}{fqdn}")
}

/// Encodes an IPv6 address as DHT value.
pub fn encode_aaaa(addr: Ipv6Addr) -> Vec<u8> {
    let mut value = Vec::with_capacity(17);
    value.push(VALUE_TYPE_AAAA);
    value.extend_from_slice(&addr.octets());
    value
}

/// Decodes the IPv6 addresses of the DHT values, skipping all other values.
///
/// Duplicates are removed while keeping the order.
pub fn decode_aaaa<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Vec<Ipv6Addr> {
    let mut addrs = Vec::new();
    for value in values {
        let addr = match value.split_first() {
            Some((&VALUE_TYPE_AAAA, octets)) => <[u8; 16]>::try_from(octets).ok(),
            _ => None,
        };
        match addr.map(Ipv6Addr::from) {
            Some(addr) if !addrs.contains(&addr) => addrs.push(addr),
            Some(_) => {}
            None => tracing::debug!(?value, "Ignoring malformed DHT value"),
        }
    }
    addrs
}

/// A name or label is not a valid host name.
#[derive(Debug, Display, Error, Clone, PartialEq, Eq)]
#[display("invalid DNS name '{_0}': {_1}")]
pub struct InvalidName(#[error(not(source))] pub String, pub &'static str);

/// Validates a single label of a host name and returns it in lowercase.
///
/// Labels must consist of 1 to 63 letters, digits and hyphens
/// and must neither start nor end with a hyphen.
pub fn validate_label(label: &str) -> Result<String, InvalidName> {
    let err = |reason| Err(InvalidName(label.to_string(), reason));
    if label.is_empty() || label.len() > 63 {
        return err("labels must have 1 to 63 characters");
    }
    if !label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return err("only letters, digits and '-' are allowed");
    }
    if label.starts_with('-') || label.ends_with('-') {
        return err("labels must not start or end with '-'");
    }
    Ok(label.to_ascii_lowercase())
}

/// Validates a name consisting of multiple labels (a trailing dot is allowed)
/// and returns it in lowercase without the trailing dot.
pub fn validate_name(name: &str) -> Result<String, InvalidName> {
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    let labels = trimmed
        .split('.')
        .map(validate_label)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|InvalidName(_, reason)| InvalidName(name.to_string(), reason))?;
    let name_lc = labels.join(".");
    if name_lc.len() > 253 {
        return Err(InvalidName(
            name.to_string(),
            "names must not exceed 253 characters",
        ));
    }
    Ok(name_lc)
}

/// Validates a name of the zone and returns it fully qualified, in lowercase and
/// without trailing dot.
///
/// The name is either relative to the zone (`xyz-service` → `xyz-service.<zone>`)
/// or already ends with the zone. The zone is expected as returned by
/// [validate_name].
pub fn qualify(name: &str, zone: &str) -> Result<String, InvalidName> {
    let name_lc = validate_name(name)?;
    if name_lc == zone {
        return Err(InvalidName(
            name.to_string(),
            "the zone itself cannot be registered",
        ));
    }
    let fqdn = if name_lc.ends_with(&format!(".{zone}")) {
        name_lc
    } else {
        format!("{name_lc}.{zone}")
    };
    if fqdn.len() > 253 {
        return Err(InvalidName(
            name.to_string(),
            "names must not exceed 253 characters",
        ));
    }
    Ok(fqdn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_name_specific() {
        assert_eq!(dht_key("k11.kira.internal"), "kira-dns:k11.kira.internal");
        assert_ne!(dht_key("k11.kira.internal"), dht_key("k12.kira.internal"));
    }

    #[test]
    fn aaaa_round_trip() {
        let addr: Ipv6Addr = "fc00:1234::abcd".parse().unwrap();
        let value = encode_aaaa(addr);
        assert_eq!(value.len(), 17);
        assert_eq!(decode_aaaa([&*value]), vec![addr]);
    }

    #[test]
    fn decode_skips_malformed_and_duplicate_values() {
        let a: Ipv6Addr = "fc00::1".parse().unwrap();
        let b: Ipv6Addr = "fc00::2".parse().unwrap();
        let (va, vb) = (encode_aaaa(a), encode_aaaa(b));
        let unknown_type = [&[0x02u8][..], &a.octets()].concat();
        let values: [&[u8]; 6] = [&va, &[], &va[..10], &unknown_type, &vb, &va];
        assert_eq!(decode_aaaa(values), vec![a, b]);
    }

    #[test]
    fn labels() {
        assert_eq!(validate_label("K11").unwrap(), "k11");
        assert_eq!(validate_label("node-1").unwrap(), "node-1");
        assert!(validate_label("").is_err());
        assert!(validate_label("-a").is_err());
        assert!(validate_label("a-").is_err());
        assert!(validate_label("a_b").is_err());
        assert!(validate_label("a.b").is_err());
        assert!(validate_label(&"a".repeat(64)).is_err());
    }

    #[test]
    fn qualified_names() {
        let zone = "kira.internal";
        assert_eq!(
            qualify("XYZ-Service", zone).unwrap(),
            "xyz-service.kira.internal"
        );
        assert_eq!(qualify("a.b", zone).unwrap(), "a.b.kira.internal");
        assert_eq!(
            qualify("xyz-service.kira.internal.", zone).unwrap(),
            "xyz-service.kira.internal"
        );
        assert!(qualify("kira.internal", zone).is_err());
        assert!(qualify("a_b", zone).is_err());
        assert!(qualify(&["a"; 125].join("."), zone).is_err());
    }

    #[test]
    fn names() {
        assert_eq!(validate_name("Kira.Internal.").unwrap(), "kira.internal");
        assert!(validate_name("kira..internal").is_err());
        assert!(validate_name("").is_err());
    }
}
