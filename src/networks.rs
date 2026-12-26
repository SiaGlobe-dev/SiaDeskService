/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: http://siaplc.ru · Part of SIA GLOBE Ecosystem. · MANIFEST-CODE-MIT */
// networks.rs — какие сети являются локальными именно для этого ПК.
//
// Доверять «всему частному» (10/8, 172.16/12, 192.168/16) нельзя: 172.16
// может быть чужой сетью котельной. Локальная сеть — только подсеть, реально
// назначенная активному интерфейсу этого ПК. Берём её из Windows
// GetAdaptersAddresses: адрес + OnLinkPrefixLength, интерфейс должен быть Up.
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN};

const ERROR_BUFFER_OVERFLOW: u32 = 111;
const LOOPBACK_CIDR: &str = "127.0.0.0/8";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Subnet {
    network: u32, // адрес сети в host-order
    pub prefix: u8,
}

impl Ipv4Subnet {
    /// Подсеть из IP-адреса интерфейса и длины маски (OnLinkPrefixLength).
    pub fn from_interface(address: Ipv4Addr, prefix: u8) -> Option<Self> {
        if prefix == 0 || prefix > 32 {
            return None;
        }
        let mask = u32::MAX << (32 - prefix as u32);
        let ip = u32::from(address);
        Some(Self { network: ip & mask, prefix })
    }

    /// Входит ли адрес клиента именно в эту непосредственно подключённую подсеть.
    pub fn contains(&self, client: Ipv4Addr) -> bool {
        if self.prefix == 0 || self.prefix > 32 {
            return false;
        }
        let mask = u32::MAX << (32 - self.prefix as u32);
        (u32::from(client) & mask) == self.network
    }
}

/// Явно добавленное администратором правило «IP» (одиночный адрес) или
/// «IP/маска» (CIDR), IPv4 или IPv6. Это дополнительный список к локальным
/// подсетям этого ПК; /0 запрещён, чтобы случайно не открыть весь интернет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustedRule {
    V4(Ipv4Subnet),
    V6 { network: u128, prefix: u8 },
}

impl TrustedRule {
    pub fn parse(text: &str) -> Option<Self> {
        let raw = text.trim();
        if raw.is_empty() { return None; }
        let (address_part, prefix_part) = match raw.split_once('/') {
            Some((a, p)) => (a.trim(), Some(p.trim())),
            None => (raw, None),
        };
        let address: IpAddr = address_part.parse().ok()?;
        match address {
            IpAddr::V4(v4) => {
                let prefix = match prefix_part {
                    Some(p) => p.parse::<u8>().ok()?,
                    None => 32,
                };
                Some(Self::V4(Ipv4Subnet::from_interface(v4, prefix)?))
            }
            IpAddr::V6(v6) => {
                let prefix = match prefix_part {
                    Some(p) => p.parse::<u8>().ok()?,
                    None => 128,
                };
                if prefix == 0 || prefix > 128 { return None; }
                let mask = u128::MAX << (128 - prefix);
                Some(Self::V6 { network: u128::from(v6) & mask, prefix })
            }
        }
    }

    pub fn contains(&self, client: IpAddr) -> bool {
        match (self, client) {
            (Self::V4(subnet), IpAddr::V4(v4)) => subnet.contains(v4),
            (Self::V6 { network, prefix }, IpAddr::V6(v6)) => {
                if *prefix == 0 || *prefix > 128 { return false; }
                let mask = u128::MAX << (128 - *prefix);
                (u128::from(v6) & mask) == *network
            }
            _ => false,
        }
    }
}

impl fmt::Display for TrustedRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(subnet) => write!(f, "{subnet}"),
            Self::V6 { network, prefix } => write!(f, "{}/{}", Ipv6Addr::from(*network), prefix),
        }
    }
}

fn tokens(raw: &[String]) -> Vec<String> {
    raw.iter()
        .flat_map(|chunk| chunk.split(|c: char| c == ',' || c == ';' || c.is_whitespace()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Строгая проверка поля из настроек: любая ошибка возвращается текстом.
pub fn parse_extra_rules(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for token in tokens(raw) {
        let Some(rule) = TrustedRule::parse(&token) else {
            return Err(format!("Неверный IP или CIDR: {token}"));
        };
        let canonical = rule.to_string();
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&canonical)) {
            out.push(canonical);
        }
    }
    Ok(out)
}

/// Нормализация при чтении старого/ручного config.json: плохие строки не
/// расширяют доверие, а просто отбрасываются.
pub fn normalize_extra_rules(raw: &[String]) -> Vec<String> {
    parse_extra_rules(raw).unwrap_or_default()
}

pub fn allowed_by_extra_rules(addr: IpAddr, rules: &[String]) -> bool {
    rules.iter().filter_map(|text| TrustedRule::parse(text)).any(|rule| rule.contains(addr))
}

impl fmt::Display for Ipv4Subnet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }
}

/// Активные IPv4-подсети, назначенные интерфейсам этого ПК.
/// Ошибка перечисления — не разрешение доверять шире: возвращаем только loopback.
pub fn local_ipv4_subnets() -> Vec<Ipv4Subnet> {
    match enumerate_active_subnets() {
        Ok(mut list) => {
            list.sort_by_key(|s| (u32::from(Ipv4Addr::from(s.network)), s.prefix));
            list.dedup();
            list
        }
        Err(_) => Vec::new(),
    }
}

/// Список для диагностики и интерфейса: фактические CIDR этого ПК.
pub fn local_networks_cidr() -> Vec<String> {
    let mut out = vec![LOOPBACK_CIDR.to_string()];
    for subnet in local_ipv4_subnets() {
        let text = subnet.to_string();
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&text)) {
            out.push(text);
        }
    }
    out
}

/// Только loopback и подсети, назначенные активному интерфейсу этого ПК.
/// Произвольные частные адреса, включая 172.16/12 и 10/8, сюда не входят.
pub fn is_local_address(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || local_ipv4_subnets().iter().any(|subnet| subnet.contains(v4))
        }
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn enumerate_active_subnets() -> Result<Vec<Ipv4Subnet>, u32> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    for _ in 0..4 {
        // Буфер выровнен под структуры Windows (u64), а не Vec<u8>.
        let words = (size as usize + 7) / 8;
        let mut buffer = vec![0u64; words.max(1)];
        size = (buffer.len() * 8) as u32;
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                ptr::null(),
                buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if rc == 0 {
            let mut found = Vec::new();
            unsafe {
                let mut adapter = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
                while !adapter.is_null() {
                    let a = &*adapter;
                    if a.OperStatus == IfOperStatusUp {
                        let mut unicast = a.FirstUnicastAddress;
                        while !unicast.is_null() {
                            let u = &*unicast;
                            let sa = u.Address;
                            if !sa.lpSockaddr.is_null()
                                && (sa.iSockaddrLength as usize) >= std::mem::size_of::<SOCKADDR_IN>()
                                && (*sa.lpSockaddr).sa_family == AF_INET
                                && u.DadState == IpDadStatePreferred
                            {
                                let sin = &*(sa.lpSockaddr as *const SOCKADDR_IN);
                                // S_addr хранится в network byte order.
                                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                                if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() {
                                    if let Some(subnet) = Ipv4Subnet::from_interface(ip, u.OnLinkPrefixLength) {
                                        found.push(subnet);
                                    }
                                }
                            }
                            unicast = u.Next;
                        }
                    }
                    adapter = a.Next;
                }
            }
            return Ok(found);
        }
        if rc != ERROR_BUFFER_OVERFLOW {
            return Err(rc);
        }
    }
    Err(ERROR_BUFFER_OVERFLOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_interface_subnet_is_trusted_not_all_private() {
        let subnet = Ipv4Subnet::from_interface(Ipv4Addr::new(192, 168, 100, 128), 24).unwrap();
        assert_eq!(subnet.to_string(), "192.168.100.0/24");
        assert!(subnet.contains(Ipv4Addr::new(192, 168, 100, 1)));
        assert!(subnet.contains(Ipv4Addr::new(192, 168, 100, 200)));
        // Чужие сети, включая RFC1918, НЕ доверяются этой подсетью.
        assert!(!subnet.contains(Ipv4Addr::new(172, 16, 0, 5)));
        assert!(!subnet.contains(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(!subnet.contains(Ipv4Addr::new(192, 168, 101, 1)));
        assert!(!subnet.contains(Ipv4Addr::new(192, 168, 99, 254)));
    }

    #[test]
    fn network_mask_uses_prefix_and_rejects_default_route() {
        let wide = Ipv4Subnet::from_interface(Ipv4Addr::new(172, 31, 5, 10), 12).unwrap();
        assert_eq!(wide.to_string(), "172.16.0.0/12");
        assert!(wide.contains(Ipv4Addr::new(172, 20, 1, 1)));
        assert!(!wide.contains(Ipv4Addr::new(172, 32, 1, 1)));
        assert!(Ipv4Subnet::from_interface(Ipv4Addr::new(192, 168, 1, 1), 0).is_none());
    }

    #[test]
    fn loopback_is_always_local() {
        assert!(is_local_address(&"127.0.0.1:5000".parse().unwrap()));
        assert!(is_local_address(&"[::1]:5000".parse().unwrap()));
    }

    #[test]
    fn explicit_single_ip_and_cidr_rules_do_not_open_all_private() {
        let one = TrustedRule::parse("203.0.113.7").unwrap().to_string();
        assert_eq!(one, "203.0.113.7/32");
        let subnet = TrustedRule::parse("172.16.5.0/24").unwrap();
        assert!(subnet.contains("172.16.5.20".parse().unwrap()));
        assert!(!subnet.contains("172.16.6.1".parse().unwrap()));
        assert!(TrustedRule::parse("172.16.5.7/0").is_none());
        assert!(TrustedRule::parse("not-an-ip").is_none());
        let rules = parse_extra_rules(&["192.0.2.10, 203.0.113.0/24\n198.51.100.5".to_string()]).unwrap();
        assert_eq!(rules, vec!["192.0.2.10/32", "203.0.113.0/24", "198.51.100.5/32"]);
        assert!(allowed_by_extra_rules("192.0.2.10".parse().unwrap(), &rules));
        assert!(!allowed_by_extra_rules("172.16.0.1".parse().unwrap(), &rules));
        let v6 = TrustedRule::parse("2001:db8::1").unwrap();
        assert!(v6.contains("2001:db8::1".parse().unwrap()));
        assert!(!v6.contains("2001:db8::2".parse().unwrap()));
        assert!(parse_extra_rules(&["bad-ip".to_string()]).is_err());
    }
}
