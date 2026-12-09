//! Minimal DNS wire format ([RFC 1035]) support for the resolver.
//!
//! Only what is needed to answer queries with a single question for the
//! KIRA zone is implemented: parsing a query (incl. detecting EDNS(0)) and
//! building responses with AAAA and SOA records.
//!
//! [RFC 1035]: https://datatracker.ietf.org/doc/html/rfc1035

use std::net::Ipv6Addr;

/// Length of the DNS header.
pub const HEADER_LEN: usize = 12;
/// Maximum message size without EDNS(0).
pub const MAX_UDP_LEN: usize = 512;
/// UDP payload size advertised with EDNS(0) (DNS flag day 2020 recommendation).
pub const EDNS_UDP_LEN: u16 = 1232;

/// Opcode of a standard query.
pub const OPCODE_QUERY: u8 = 0;

/// Record type A.
pub const TYPE_A: u16 = 1;
/// Record type SOA.
pub const TYPE_SOA: u16 = 6;
/// Record type AAAA.
pub const TYPE_AAAA: u16 = 28;
/// Pseudo record type OPT of EDNS(0).
pub const TYPE_OPT: u16 = 41;
/// Query type ANY.
pub const TYPE_ANY: u16 = 255;

/// Class IN (Internet).
pub const CLASS_IN: u16 = 1;
/// Query class ANY.
pub const CLASS_ANY: u16 = 255;

const FLAG_QR: u16 = 0x8000;
const FLAG_AA: u16 = 0x0400;
const FLAG_RD: u16 = 0x0100;
const FLAG_RA: u16 = 0x0080;

/// Response codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Rcode {
    /// No error condition.
    NoError = 0,
    /// The query could not be interpreted.
    FormErr = 1,
    /// The query could not be processed due to a problem with the server.
    ServFail = 2,
    /// The queried name does not exist.
    NxDomain = 3,
    /// The kind of query is not supported.
    NotImp = 4,
    /// The server refuses to answer the query.
    Refused = 5,
}

/// The header fields of a query relevant to the resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Identifier copied into the response.
    pub id: u16,
    /// Whether the message is a response.
    pub qr: bool,
    /// Kind of query.
    pub opcode: u8,
    /// Recursion desired, copied into the response.
    pub rd: bool,
    /// Number of questions.
    pub qdcount: u16,
}

impl Header {
    /// Parses the header of a message.
    ///
    /// Returns [None] if the message is too short to be a DNS message.
    pub fn parse(msg: &[u8]) -> Option<Self> {
        if msg.len() < HEADER_LEN {
            return None;
        }
        let flags = u16::from_be_bytes([msg[2], msg[3]]);
        Some(Self {
            id: u16::from_be_bytes([msg[0], msg[1]]),
            qr: flags & FLAG_QR != 0,
            opcode: ((flags >> 11) & 0xF) as u8,
            rd: flags & FLAG_RD != 0,
            qdcount: u16::from_be_bytes([msg[4], msg[5]]),
        })
    }
}

/// The (single) question of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// Queried name in lowercase without the trailing dot, e.g. `k11.kira.internal`.
    ///
    /// The root name is represented by the empty string.
    pub name: String,
    /// Queried record type.
    pub qtype: u16,
    /// Queried class.
    pub qclass: u16,
    /// The question exactly as it was received (to be echoed in the response).
    pub raw: Vec<u8>,
}

/// A parsed query with a single question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// Header of the query.
    pub header: Header,
    /// The question.
    pub question: Question,
    /// The UDP payload size the client supports if it uses EDNS(0).
    pub edns_udp_len: Option<u16>,
}

/// Errors parsing a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The message ended prematurely.
    Truncated,
    /// A name in the message is malformed or uses compression.
    BadName,
}

impl Query {
    /// Parses a query with exactly one question.
    ///
    /// The header must be checked before (see [Header::parse]).
    pub fn parse(msg: &[u8]) -> Result<Self, ParseError> {
        let header = Header::parse(msg).ok_or(ParseError::Truncated)?;
        let mut pos = HEADER_LEN;

        let (name, after_name) = read_name(msg, pos)?;
        let qtype = read_u16(msg, after_name)?;
        let qclass = read_u16(msg, after_name + 2)?;
        let question = Question {
            name,
            qtype,
            qclass,
            raw: msg[pos..after_name + 4].to_vec(),
        };
        pos = after_name + 4;

        // look for the OPT record of EDNS(0), answer and authority sections of queries are skipped
        let ancount = read_u16(msg, 6)?;
        let nscount = read_u16(msg, 8)?;
        let arcount = read_u16(msg, 10)?;
        let mut edns_udp_len = None;
        for i in 0..(u32::from(ancount) + u32::from(nscount) + u32::from(arcount)) {
            let (_, after_name) = skip_name(msg, pos)?;
            let rtype = read_u16(msg, after_name)?;
            let class = read_u16(msg, after_name + 2)?;
            let rdlen = usize::from(read_u16(msg, after_name + 8)?);
            pos = after_name + 10 + rdlen;
            if pos > msg.len() {
                return Err(ParseError::Truncated);
            }
            if rtype == TYPE_OPT && i >= u32::from(ancount) + u32::from(nscount) {
                edns_udp_len = Some(class.max(MAX_UDP_LEN as u16));
            }
        }

        Ok(Self {
            header,
            question,
            edns_udp_len,
        })
    }

    /// The maximum size of a response to this query.
    pub fn max_response_len(&self) -> usize {
        match self.edns_udp_len {
            Some(len) => usize::from(len.min(EDNS_UDP_LEN)),
            None => MAX_UDP_LEN,
        }
    }
}

fn read_u16(msg: &[u8], pos: usize) -> Result<u16, ParseError> {
    msg.get(pos..pos + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or(ParseError::Truncated)
}

/// Reads an uncompressed name, returns it in lowercase and the position after it.
fn read_name(msg: &[u8], mut pos: usize) -> Result<(String, usize), ParseError> {
    let mut name = String::new();
    loop {
        let len = usize::from(*msg.get(pos).ok_or(ParseError::Truncated)?);
        pos += 1;
        if len == 0 {
            return Ok((name, pos));
        }
        // no compression pointers in questions of queries
        if len > 63 {
            return Err(ParseError::BadName);
        }
        let label = msg.get(pos..pos + len).ok_or(ParseError::Truncated)?;
        if label.contains(&b'.') || !label.is_ascii() {
            return Err(ParseError::BadName);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(label.iter().map(|b| char::from(b.to_ascii_lowercase())));
        if name.len() > 253 {
            return Err(ParseError::BadName);
        }
        pos += len;
    }
}

/// Skips a (possibly compressed) name, returns its start and the position after it.
fn skip_name(msg: &[u8], mut pos: usize) -> Result<(usize, usize), ParseError> {
    let start = pos;
    loop {
        let len = *msg.get(pos).ok_or(ParseError::Truncated)?;
        match len {
            0 => return Ok((start, pos + 1)),
            l if l & 0xC0 == 0xC0 => return Ok((start, pos + 2)),
            l if l > 63 => return Err(ParseError::BadName),
            l => pos += 1 + usize::from(l),
        }
    }
}

/// Appends a name given in dotted notation (without trailing dot) uncompressed.
fn write_name(buf: &mut Vec<u8>, name: &str) {
    for label in name.split('.').filter(|l| !l.is_empty()) {
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
}

/// Values of the SOA record of the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Soa {
    /// Name of the zone (owner of the record).
    pub zone: String,
    /// TTL of the SOA record and of negative answers.
    pub ttl: u32,
}

impl Soa {
    fn write(&self, buf: &mut Vec<u8>) {
        write_name(buf, &self.zone);
        buf.extend_from_slice(&TYPE_SOA.to_be_bytes());
        buf.extend_from_slice(&CLASS_IN.to_be_bytes());
        buf.extend_from_slice(&self.ttl.to_be_bytes());
        let rdlen_pos = buf.len();
        buf.extend_from_slice(&[0, 0]);
        // MNAME: the zone itself, RNAME: hostmaster.<zone>
        write_name(buf, &self.zone);
        write_name(buf, &format!("hostmaster.{}", self.zone));
        // serial, refresh, retry, expire
        for value in [1u32, 3600, 600, 86400] {
            buf.extend_from_slice(&value.to_be_bytes());
        }
        // minimum: TTL of negative answers
        buf.extend_from_slice(&self.ttl.to_be_bytes());
        let rdlen = (buf.len() - rdlen_pos - 2) as u16;
        buf[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());
    }
}

/// Builder of a response to a [Query].
#[derive(Debug, Clone)]
pub struct Response<'a> {
    query: &'a Query,
    rcode: Rcode,
    authoritative: bool,
    aaaa: Vec<Ipv6Addr>,
    ttl: u32,
    soa_answer: Option<Soa>,
    soa_authority: Option<Soa>,
}

impl<'a> Response<'a> {
    /// Creates a response with the given [Rcode] and no records.
    pub fn new(query: &'a Query, rcode: Rcode) -> Self {
        Self {
            query,
            rcode,
            authoritative: false,
            aaaa: Vec::new(),
            ttl: 0,
            soa_answer: None,
            soa_authority: None,
        }
    }

    /// Marks the response as authoritative.
    pub fn authoritative(mut self) -> Self {
        self.authoritative = true;
        self
    }

    /// Answers the question with AAAA records.
    pub fn aaaa(mut self, addrs: impl IntoIterator<Item = Ipv6Addr>, ttl: u32) -> Self {
        self.aaaa.extend(addrs);
        self.ttl = ttl;
        self
    }

    /// Answers the question with the SOA record.
    pub fn soa_answer(mut self, soa: Soa) -> Self {
        self.soa_answer = Some(soa);
        self
    }

    /// Adds the SOA record to the authority section (negative answers).
    pub fn soa_authority(mut self, soa: Soa) -> Self {
        self.soa_authority = Some(soa);
        self
    }

    /// Serializes the response.
    ///
    /// AAAA records which don't fit into the maximum response size of the
    /// query are left out.
    pub fn build(self) -> Vec<u8> {
        let max_len = self.query.max_response_len();
        let mut buf = Vec::with_capacity(max_len);

        let mut flags = FLAG_QR | FLAG_RA | u16::from(self.query.header.opcode & 0xF) << 11;
        if self.authoritative {
            flags |= FLAG_AA;
        }
        if self.query.header.rd {
            flags |= FLAG_RD;
        }
        flags |= self.rcode as u16;
        buf.extend_from_slice(&self.query.header.id.to_be_bytes());
        buf.extend_from_slice(&flags.to_be_bytes());
        // counts are filled in below
        buf.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        buf.extend_from_slice(&self.query.question.raw);

        let mut authority = Vec::new();
        if let Some(soa) = &self.soa_authority {
            soa.write(&mut authority);
        }
        let mut additional = Vec::new();
        if self.query.edns_udp_len.is_some() {
            // OPT: root name, type, UDP payload size, extended RCODE/version/flags, no options
            additional.push(0);
            additional.extend_from_slice(&TYPE_OPT.to_be_bytes());
            additional.extend_from_slice(&EDNS_UDP_LEN.to_be_bytes());
            additional.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        }
        let reserved = authority.len() + additional.len();

        let mut ancount = 0u16;
        if let Some(soa) = &self.soa_answer {
            soa.write(&mut buf);
            ancount += 1;
        }
        for addr in &self.aaaa {
            // pointer to the name in the question, type, class, TTL, RDLENGTH, address
            const RECORD_LEN: usize = 2 + 2 + 2 + 4 + 2 + 16;
            if buf.len() + RECORD_LEN + reserved > max_len {
                log::debug!(target: "dns", "Omitting AAAA records exceeding the maximum response size");
                break;
            }
            buf.extend_from_slice(&0xC00Cu16.to_be_bytes());
            buf.extend_from_slice(&TYPE_AAAA.to_be_bytes());
            buf.extend_from_slice(&CLASS_IN.to_be_bytes());
            buf.extend_from_slice(&self.ttl.to_be_bytes());
            buf.extend_from_slice(&16u16.to_be_bytes());
            buf.extend_from_slice(&addr.octets());
            ancount += 1;
        }

        let nscount = u16::from(self.soa_authority.is_some());
        let arcount = u16::from(self.query.edns_udp_len.is_some());
        buf.extend_from_slice(&authority);
        buf.extend_from_slice(&additional);
        buf[6..8].copy_from_slice(&ancount.to_be_bytes());
        buf[8..10].copy_from_slice(&nscount.to_be_bytes());
        buf[10..12].copy_from_slice(&arcount.to_be_bytes());
        buf
    }
}

/// Builds a response consisting only of a header with the [Rcode].
///
/// Used if the question of the query could not be parsed.
pub fn header_only_response(header: &Header, rcode: Rcode) -> Vec<u8> {
    let mut flags = FLAG_QR | FLAG_RA | u16::from(header.opcode & 0xF) << 11 | rcode as u16;
    if header.rd {
        flags |= FLAG_RD;
    }
    let mut buf = Vec::with_capacity(HEADER_LEN);
    buf.extend_from_slice(&header.id.to_be_bytes());
    buf.extend_from_slice(&flags.to_be_bytes());
    buf.extend_from_slice(&[0; 8]);
    buf
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a query as sent by a stub resolver.
    pub(crate) fn query(id: u16, name: &str, qtype: u16, edns: bool) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&FLAG_RD.to_be_bytes());
        buf.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, u8::from(edns)]);
        write_name(&mut buf, name);
        buf.extend_from_slice(&qtype.to_be_bytes());
        buf.extend_from_slice(&CLASS_IN.to_be_bytes());
        if edns {
            buf.push(0);
            buf.extend_from_slice(&TYPE_OPT.to_be_bytes());
            buf.extend_from_slice(&4096u16.to_be_bytes());
            buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        }
        buf
    }

    /// The relevant content of a parsed response.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Parsed {
        pub id: u16,
        pub rcode: u8,
        pub aa: bool,
        pub tc: bool,
        pub aaaa: Vec<Ipv6Addr>,
        pub answer_types: Vec<u16>,
        pub authority_types: Vec<u16>,
        pub additional_types: Vec<u16>,
    }

    /// Parses a response built by [Response].
    pub(crate) fn parse_response(msg: &[u8]) -> Parsed {
        let flags = read_u16(msg, 2).unwrap();
        assert_ne!(flags & FLAG_QR, 0, "must be a response");
        let counts: Vec<u16> = (0..4).map(|i| read_u16(msg, 4 + 2 * i).unwrap()).collect();
        let mut pos = HEADER_LEN;
        for _ in 0..counts[0] {
            pos = skip_name(msg, pos).unwrap().1 + 4;
        }
        let mut sections = [Vec::new(), Vec::new(), Vec::new()];
        let mut aaaa = Vec::new();
        for (section, count) in sections.iter_mut().zip(&counts[1..]) {
            for _ in 0..*count {
                let after_name = skip_name(msg, pos).unwrap().1;
                let rtype = read_u16(msg, after_name).unwrap();
                let rdlen = usize::from(read_u16(msg, after_name + 8).unwrap());
                let rdata = &msg[after_name + 10..after_name + 10 + rdlen];
                if rtype == TYPE_AAAA {
                    aaaa.push(Ipv6Addr::from(<[u8; 16]>::try_from(rdata).unwrap()));
                }
                section.push(rtype);
                pos = after_name + 10 + rdlen;
            }
        }
        assert_eq!(pos, msg.len(), "no trailing bytes");
        let [answer_types, authority_types, additional_types] = sections;
        Parsed {
            id: read_u16(msg, 0).unwrap(),
            rcode: (flags & 0xF) as u8,
            aa: flags & FLAG_AA != 0,
            tc: flags & 0x0200 != 0,
            aaaa,
            answer_types,
            authority_types,
            additional_types,
        }
    }

    #[test]
    fn parse_query_lowercases_name() {
        let msg = query(7, "K11.Kira.Internal", TYPE_AAAA, false);
        let q = Query::parse(&msg).unwrap();
        assert_eq!(q.header.id, 7);
        assert!(q.header.rd);
        assert_eq!(q.question.name, "k11.kira.internal");
        assert_eq!(q.question.qtype, TYPE_AAAA);
        assert_eq!(q.edns_udp_len, None);
        assert_eq!(q.max_response_len(), MAX_UDP_LEN);
    }

    #[test]
    fn parse_query_detects_edns() {
        let q = Query::parse(&query(1, "k11.kira.internal", TYPE_AAAA, true)).unwrap();
        assert_eq!(q.edns_udp_len, Some(4096));
        assert_eq!(q.max_response_len(), usize::from(EDNS_UDP_LEN));
    }

    #[test]
    fn parse_query_errors() {
        let msg = query(1, "k11.kira.internal", TYPE_AAAA, false);
        assert_eq!(
            Query::parse(&msg[..msg.len() - 1]),
            Err(ParseError::Truncated)
        );
        let mut compressed = msg[..HEADER_LEN].to_vec();
        compressed.extend_from_slice(&[0xC0, 0x0C, 0, 28, 0, 1]);
        assert_eq!(Query::parse(&compressed), Err(ParseError::BadName));
    }

    #[test]
    fn response_with_aaaa_records() {
        let msg = query(42, "k11.kira.internal", TYPE_AAAA, true);
        let q = Query::parse(&msg).unwrap();
        let addrs = vec!["fc00::1".parse().unwrap(), "fc00::2".parse().unwrap()];
        let rsp = Response::new(&q, Rcode::NoError)
            .authoritative()
            .aaaa(addrs.clone(), 60)
            .build();
        let parsed = parse_response(&rsp);
        assert_eq!(parsed.id, 42);
        assert_eq!(parsed.rcode, 0);
        assert!(parsed.aa);
        assert_eq!(parsed.aaaa, addrs);
        assert_eq!(parsed.additional_types, vec![TYPE_OPT]);
    }

    #[test]
    fn response_with_soa_authority() {
        let q = Query::parse(&query(1, "k11.kira.internal", TYPE_A, false)).unwrap();
        let soa = Soa {
            zone: "kira.internal".to_string(),
            ttl: 10,
        };
        let rsp = Response::new(&q, Rcode::NxDomain)
            .soa_authority(soa)
            .build();
        let parsed = parse_response(&rsp);
        assert_eq!(parsed.rcode, Rcode::NxDomain as u8);
        assert!(parsed.answer_types.is_empty());
        assert_eq!(parsed.authority_types, vec![TYPE_SOA]);
        assert!(parsed.additional_types.is_empty());
    }

    #[test]
    fn response_respects_size_limit() {
        let q = Query::parse(&query(1, "k11.kira.internal", TYPE_AAAA, false)).unwrap();
        let addrs = (0..100u16).map(|i| Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, i));
        let rsp = Response::new(&q, Rcode::NoError).aaaa(addrs, 60).build();
        assert!(rsp.len() <= MAX_UDP_LEN);
        assert!(!parse_response(&rsp).aaaa.is_empty());
    }
}
