use std::net::{IpAddr, Ipv4Addr};

/// Classify IP literals using the IANA special-purpose address registries.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let segments = ip.segments();
            if let [0x64, 0xff9b, 0, 0, 0, 0, high, low] = segments {
                return is_public_v4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)));
            }
            matches!(segments[0], 0x2000..=0x3fff)
                && !matches!(
                    segments,
                    [0x2001, 0..=0x01ff | 0x0db8, ..] // IETF protocol assignments and documentation
                        | [0x2002, ..] // 6to4
                        | [0x2620, 0x4f, 0x8000, ..] // Direct Delegation AS112
                        | [0x3fff, 0..=0x0fff, ..] // Documentation
                )
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0, 0..=8 | 11..=255] // .9 and .10 are globally reachable
            | [192, 0, 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}
