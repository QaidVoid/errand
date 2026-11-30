//! The shared judgement of whether an address is one this host may dial.
//!
//! A name that is allowed by a policy is still not safe to connect to before
//! its address has been checked. A service that hands out a hostname can point
//! it at a host-internal address, and resolving a name a second time for the
//! connection could reach a different one than the address that was checked.
//! This module owns both the rule and the resolution, so the broker and the
//! attachment fetch judge a name the same way and connect to the address they
//! judged rather than resolving it again.

use std::future::Future;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Whether an IPv4 address is one the host must not connect to.
///
/// The judgement runs on the host, so a connection reaches the host's own
/// network from the host's position. Loopback, the private ranges,
/// link-local, and the carrier range are the host and its neighbours, not the
/// internet a caller is allowed out to. Reaching them through a broker would
/// be a way back into the host that the network namespace was built to close.
///
/// The ranges reserved for documentation, benchmarking, protocol assignments
/// and 6to4 relaying are refused as well. They are not the host's own, but
/// nothing a caller legitimately talks to answers on them, so a name that
/// resolves there resolved to nothing worth dialling.
pub fn is_private_v4(address: &str) -> bool {
    // An address the judgement cannot read is not one it should dial, so a
    // spelling the parser refuses counts as internal rather than as public.
    let Ok(address) = address.parse::<Ipv4Addr>() else {
        return true;
    };
    let [first, second, third, _] = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_multicast()
        // The TEST-NET ranges, which exist to appear in prose.
        || address.is_documentation()
        // `this network`, which std has no stable name for.
        || first == 0
        // Carrier-grade NAT, 100.64.0.0/10, likewise unnamed on stable.
        || (first == 100 && (64..=127).contains(&second))
        // IETF protocol assignments, 192.0.0.0/24.
        || (first == 192 && second == 0 && third == 0)
        // The 6to4 relay anycast address, 192.88.99.0/24.
        || (first == 192 && second == 88 && third == 99)
        // Benchmarking, 198.18.0.0/15.
        || (first == 198 && (18..=19).contains(&second))
        // Azure's WireServer and platform address. It is public by number,
        // but the fabric intercepts it inside every guest, so nothing a
        // caller legitimately dials answers there.
        || address == Ipv4Addr::new(168, 63, 129, 16)
        // Everything above multicast is reserved, and the last of it is the
        // broadcast address.
        || first >= 240
}

/// The eight groups of an IPv6 address, or nothing when it is not one.
///
/// Parsed rather than matched. The same address has many spellings, and
/// `::ffff:7f00:1`, `::ffff:127.0.0.1` and `0:0:0:0:0:ffff:7f00:1` are all
/// loopback: judging the text instead of the value lets the spelling decide
/// whether a host is internal.
pub fn v6_groups(address: &str) -> Option<Vec<u32>> {
    let bare = address
        .to_lowercase()
        .split('%')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if bare.is_empty() {
        return None;
    }
    // A trailing dotted quad carries the low 32 bits, as in `::ffff:127.0.0.1`.
    let mut text = bare.clone();
    if let Some((head, quad)) = bare.rsplit_once(':') {
        let octets: Vec<&str> = quad.split('.').collect();
        if octets.len() == 4
            && octets
                .iter()
                .all(|part| part.parse::<i64>().is_ok_and(|n| (0..=255).contains(&n)))
        {
            let numbers: Vec<i64> = octets
                .iter()
                .map(|part| part.parse().expect("checked above"))
                .collect();
            let high = (numbers[0] << 8) | numbers[1];
            let low = (numbers[2] << 8) | numbers[3];
            text = format!("{head}:{high:x}:{low:x}");
        }
    }

    let halves: Vec<&str> = text.split("::").collect();
    if halves.len() > 2 {
        return None;
    }
    let read = |part: &str| -> Option<Vec<u32>> {
        if part.is_empty() {
            return Some(Vec::new());
        }
        let mut groups = Vec::new();
        for piece in part.split(':') {
            let valid = (1..=4).contains(&piece.len())
                && piece.bytes().all(|byte| byte.is_ascii_hexdigit());
            if !valid {
                return None;
            }
            groups.push(u32::from_str_radix(piece, 16).expect("hex digits"));
        }
        Some(groups)
    };

    let head = read(halves[0])?;
    if halves.len() == 1 {
        return (head.len() == 8).then_some(head);
    }

    let tail = read(halves[1])?;
    let gap = 8_usize.checked_sub(head.len() + tail.len())?;
    if gap < 1 {
        return None;
    }
    let mut groups = head;
    groups.extend(std::iter::repeat_n(0, gap));
    groups.extend(tail);
    Some(groups)
}

/// Whether an IPv6 address is one the host must not connect to.
#[expect(clippy::many_single_char_names)]
pub fn is_private_v6(address: &str) -> bool {
    let Some(groups) = v6_groups(address) else {
        // Not an address this can read, so not one it should dial.
        return true;
    };
    if groups.len() != 8 {
        return true;
    }
    let [a, b, c, d, e, f, g, h] = groups[..] else {
        return true;
    };
    let leading = a | b | c | d | e;

    // A v4 address wearing a v6 coat reaches the same v4 host, so it is judged
    // as the v4 it carries: `::ffff:a.b.c.d` mapped, `::a.b.c.d` compatible,
    // and the NAT64 prefix, which is a translation of one too.
    let carries_v4 = (leading == 0 && f == 0xffff)
        || (leading == 0 && f == 0 && !(g == 0 && (h == 0 || h == 1)))
        || (a == 0x0064 && b == 0xff9b);
    if carries_v4 {
        let v4 = format!("{}.{}.{}.{}", g >> 8, g & 0xff, h >> 8, h & 0xff);
        return is_private_v4(&v4);
    }

    if leading == 0 && f == 0 && g == 0 && (h == 0 || h == 1) {
        return true; // :: and ::1
    }
    if (a & 0xffc0) == 0xfe80 {
        return true; // link-local
    }
    if (a & 0xfe00) == 0xfc00 {
        return true; // unique local
    }
    if (a & 0xff00) == 0xff00 {
        return true; // multicast
    }
    false
}

/// Whether a literal IP address is a host-internal one.
pub fn is_private_address(address: &str) -> bool {
    if address.contains(':') {
        is_private_v6(address)
    } else {
        is_private_v4(address)
    }
}

/// What one resolution returns: addresses in resolver order.
pub type ResolveFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;

/// Resolves names to addresses, injected so a test answers from a table.
pub type Resolve = Arc<dyn Fn(String) -> ResolveFuture + Send + Sync>;

/// How long resolving a name may take before giving up on it.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolves a target to the addresses a connection may be made to, in
/// resolver order.
///
/// A name is resolved here and the result is judged, so a name on an
/// allowlist that points at the host's own network, whether by mistake or to
/// slip past the allowlist, is refused. The connection is then made to the
/// addresses that were judged rather than to the name resolved a second time,
/// so what was checked is what is used.
///
/// `allow_internal` relaxes this for a literal address only. An operator
/// naming `10.0.0.5` has said which machine they mean, and no one else can
/// change what that points at. A name resolving somewhere internal stays
/// refused even then, because what a name points at is not the operator's to
/// decide.
///
/// A name that does not resolve is told apart from one that resolves only
/// somewhere internal, because the fix for each is different: the first is
/// this host's resolver, the second is the name or the allowlist.
pub async fn public_addresses(
    host: &str,
    allow_internal: bool,
    resolve: Option<&Resolve>,
) -> Result<Vec<String>, NoAddress> {
    let literal =
        host.split('.').count() == 4 && host.parse::<Ipv4Addr>().is_ok() || host.contains(':');
    if literal {
        if allow_internal || !is_private_address(host) {
            return Ok(vec![host.to_owned()]);
        }
        return Err(NoAddress::Internal);
    }
    let addresses = match resolve {
        Some(resolve) => resolve(host.to_owned()).await,
        None => default_resolve(host).await,
    }
    .map_err(NoAddress::Unresolved)?;
    if addresses.is_empty() {
        return Err(NoAddress::Unresolved(
            "the resolver found no address".to_owned(),
        ));
    }
    let public: Vec<String> = addresses
        .into_iter()
        .filter(|address| !is_private_address(address))
        .collect();
    if public.is_empty() {
        Err(NoAddress::Internal)
    } else {
        Ok(public)
    }
}

/// Why a target has no address a connection may be made to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAddress {
    /// The name did not resolve, for the reason given. Names are resolved on
    /// this host, with this host's resolver, not a caller's.
    Unresolved(String),
    /// Every address it resolves to is on the host's own network.
    Internal,
}

async fn default_resolve(name: &str) -> Result<Vec<String>, String> {
    tokio::net::lookup_host((name, 0_u16))
        .await
        .map(|addrs| addrs.map(|addr| addr.ip().to_string()).collect())
        .map_err(|error| error.to_string())
}
