//! Minimal DNS wire format support for the resolver.
//!
//! Only what is needed is implemented:
//! - queries with a single question for the KIRA zone ([RFC 1035]): parsing a query
//!   (incl. detecting EDNS(0)) and building responses with AAAA and SOA records,
//! - dynamic updates ([RFC 2136]) with the Update Lease option ([RFC 9664]): parsing an
//!   update and building its response.
//!
//! [RFC 1035]: https://datatracker.ietf.org/doc/html/rfc1035
//! [RFC 2136]: https://datatracker.ietf.org/doc/html/rfc2136
//! [RFC 9664]: https://datatracker.ietf.org/doc/html/rfc9664

use std::net::Ipv6Addr;

/// Length of the DNS header.
pub const HEADER_LEN: usize = 12;
/// Maximum message size without EDNS(0).
pub const MAX_UDP_LEN: usize = 512;
/// UDP payload size advertised with EDNS(0) (DNS flag day 2020 recommendation).
pub const EDNS_UDP_LEN: u16 = 1232;

/// Opcode of a standard query.
pub const OPCODE_QUERY: u8 = 0;
/// Opcode of a dynamic update (RFC 2136).
pub const OPCODE_UPDATE: u8 = 5;

/// Record type A.
#[cfg(test)]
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
/// Class NONE: deletes a single record in an update (RFC 2136, section 2.5.4).
pub const CLASS_NONE: u16 = 254;
/// Query class ANY; deletes a whole RRset in an update (RFC 2136, section 2.5.2).
pub const CLASS_ANY: u16 = 255;

/// Option code of the Update Lease option of EDNS(0) (RFC 9664).
pub const OPTION_UPDATE_LEASE: u16 = 2;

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
    /// The message could not be interpreted.
    FormErr = 1,
    /// The message could not be processed due to a problem with the server.
    ServFail = 2,
    /// The queried name does not exist.
    NxDomain = 3,
    /// The kind of message is not supported.
    NotImp = 4,
    /// The server refuses to process the message.
    Refused = 5,
    /// The server is not authoritative for the zone of an update.
    NotAuth = 9,
    /// A name of an update is outside of its zone.
    NotZone = 10,
}

/// The header fields of a message relevant to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Identifier copied into the response.
    pub id: u16,
    /// Whether the message is a response.
    pub qr: bool,
    /// Kind of message.
    pub opcode: u8,
    /// Recursion desired, copied into the response.
    pub rd: bool,
    /// Number of questions; of zones in an update.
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

/// The (single) question of a query, or the zone of an update.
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

/// Errors parsing a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The message ended prematurely.
    Truncated,
    /// A name in the message is malformed or uses compression where it isn't allowed.
    BadName,
    /// The message is malformed otherwise, e.g. its counts or an option.
    Malformed,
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

/// The Update Lease option of EDNS(0) (RFC 9664, section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    /// Lease of the records in seconds: desired in a request, granted in a response.
    pub lease: u32,
    /// Lease of KEY records in seconds, only in the 8-byte variant.
    pub key_lease: Option<u32>,
}

/// A record of the update section of an update (RFC 2136, section 2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRecord {
    /// Owner name in lowercase without the trailing dot.
    pub name: String,
    /// Record type.
    pub rtype: u16,
    /// Class: [CLASS_IN] adds, [CLASS_ANY] and [CLASS_NONE] delete.
    pub class: u16,
    /// TTL of an added record; 0 for deletions.
    pub ttl: u32,
    /// Record data.
    pub rdata: Vec<u8>,
}

/// A parsed dynamic update (RFC 2136).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// Header of the update.
    pub header: Header,
    /// The zone section.
    pub zone: Question,
    /// Number of prerequisites.
    pub prerequisites: u16,
    /// The update section.
    pub updates: Vec<UpdateRecord>,
    /// Whether the update uses EDNS(0).
    pub edns: bool,
    /// The Update Lease option, if the update carries one.
    pub lease: Option<Lease>,
}

impl Update {
    /// Parses an update with exactly one zone.
    ///
    /// The header must be checked before (see [Header::parse]). Names may be compressed.
    pub fn parse(msg: &[u8]) -> Result<Self, ParseError> {
        let header = Header::parse(msg).ok_or(ParseError::Truncated)?;
        if header.qdcount != 1 {
            return Err(ParseError::Malformed);
        }
        let prerequisites = read_u16(msg, 6)?;
        let upcount = read_u16(msg, 8)?;
        let adcount = read_u16(msg, 10)?;

        let (name, after_name) = read_name_compressed(msg, HEADER_LEN)?;
        let zone = Question {
            name,
            qtype: read_u16(msg, after_name)?,
            qclass: read_u16(msg, after_name + 2)?,
            raw: msg
                .get(HEADER_LEN..after_name + 4)
                .ok_or(ParseError::Truncated)?
                .to_vec(),
        };
        let mut pos = after_name + 4;

        for _ in 0..prerequisites {
            pos = read_record(msg, pos)?.1;
        }
        let mut updates = Vec::with_capacity(usize::from(upcount));
        for _ in 0..upcount {
            let (record, next) = read_record(msg, pos)?;
            updates.push(record);
            pos = next;
        }
        let mut edns = false;
        let mut lease = None;
        for _ in 0..adcount {
            let (record, next) = read_record(msg, pos)?;
            pos = next;
            if record.rtype == TYPE_OPT {
                edns = true;
                lease = read_lease(&record.rdata)?;
            }
        }

        Ok(Self {
            header,
            zone,
            prerequisites,
            updates,
            edns,
            lease,
        })
    }
}

/// Reads a resource record with a possibly compressed owner name, returns it and the
/// position after it.
fn read_record(msg: &[u8], pos: usize) -> Result<(UpdateRecord, usize), ParseError> {
    let (name, after_name) = read_name_compressed(msg, pos)?;
    let rtype = read_u16(msg, after_name)?;
    let class = read_u16(msg, after_name + 2)?;
    let ttl =
        u32::from(read_u16(msg, after_name + 4)?) << 16 | u32::from(read_u16(msg, after_name + 6)?);
    let rdlen = usize::from(read_u16(msg, after_name + 8)?);
    let start = after_name + 10;
    let rdata = msg
        .get(start..start + rdlen)
        .ok_or(ParseError::Truncated)?
        .to_vec();
    let record = UpdateRecord {
        name,
        rtype,
        class,
        ttl,
        rdata,
    };
    Ok((record, start + rdlen))
}

/// Reads the Update Lease option among the options of an OPT record.
fn read_lease(options: &[u8]) -> Result<Option<Lease>, ParseError> {
    let mut lease = None;
    let mut pos = 0;
    while pos < options.len() {
        let code = read_u16(options, pos)?;
        let len = usize::from(read_u16(options, pos + 2)?);
        let data = options
            .get(pos + 4..pos + 4 + len)
            .ok_or(ParseError::Truncated)?;
        if code == OPTION_UPDATE_LEASE {
            let u32_at = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
            lease = Some(match len {
                4 => Lease {
                    lease: u32_at(0),
                    key_lease: None,
                },
                8 => Lease {
                    lease: u32_at(0),
                    key_lease: Some(u32_at(4)),
                },
                _ => return Err(ParseError::Malformed),
            });
        }
        pos += 4 + len;
    }
    Ok(lease)
}

fn read_u16(msg: &[u8], pos: usize) -> Result<u16, ParseError> {
    msg.get(pos..pos + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or(ParseError::Truncated)
}

/// Appends a label to a name in lowercase, checking the label and the length.
fn push_label(name: &mut String, label: &[u8]) -> Result<(), ParseError> {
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
    Ok(())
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
        push_label(&mut name, label)?;
        pos += len;
    }
}

/// Reads a possibly compressed name, returns it in lowercase and the position after it.
///
/// Compression pointers must point backwards, so a name can't loop.
fn read_name_compressed(msg: &[u8], start: usize) -> Result<(String, usize), ParseError> {
    let mut name = String::new();
    let mut pos = start;
    // position after the name where it started, once a pointer was followed
    let mut end = None;
    loop {
        let len = *msg.get(pos).ok_or(ParseError::Truncated)?;
        match len {
            0 => return Ok((name, end.unwrap_or(pos + 1))),
            l if l & 0xC0 == 0xC0 => {
                let pointer = usize::from(read_u16(msg, pos)? & 0x3FFF);
                if pointer >= pos {
                    return Err(ParseError::BadName);
                }
                end.get_or_insert(pos + 2);
                pos = pointer;
            }
            l if l > 63 => return Err(ParseError::BadName),
            l => {
                let len = usize::from(l);
                let label = msg
                    .get(pos + 1..pos + 1 + len)
                    .ok_or(ParseError::Truncated)?;
                push_label(&mut name, label)?;
                pos += 1 + len;
            }
        }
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

/// Appends an OPT record of EDNS(0) with the given options.
fn write_opt(buf: &mut Vec<u8>, options: &[u8]) {
    // root name, type, UDP payload size, extended RCODE/version/flags, options
    buf.push(0);
    buf.extend_from_slice(&TYPE_OPT.to_be_bytes());
    buf.extend_from_slice(&EDNS_UDP_LEN.to_be_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(options.len() as u16).to_be_bytes());
    buf.extend_from_slice(options);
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
            write_opt(&mut additional, &[]);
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
                tracing::debug!("Omitting AAAA records exceeding the maximum response size");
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

/// Builds the response to an [Update]: the zone section is echoed.
///
/// An update using EDNS(0) gets an OPT record, carrying the Update Lease option if `lease`
/// is given (RFC 9664, section 4.3).
pub fn update_response(update: &Update, rcode: Rcode, lease: Option<Lease>) -> Vec<u8> {
    let flags = FLAG_QR | u16::from(OPCODE_UPDATE) << 11 | rcode as u16;
    let mut buf = Vec::with_capacity(HEADER_LEN + update.zone.raw.len() + 23);
    buf.extend_from_slice(&update.header.id.to_be_bytes());
    buf.extend_from_slice(&flags.to_be_bytes());
    buf.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, u8::from(update.edns)]);
    buf.extend_from_slice(&update.zone.raw);
    if update.edns {
        let mut options = Vec::new();
        if let Some(lease) = lease {
            let len: u16 = if lease.key_lease.is_some() { 8 } else { 4 };
            options.extend_from_slice(&OPTION_UPDATE_LEASE.to_be_bytes());
            options.extend_from_slice(&len.to_be_bytes());
            options.extend_from_slice(&lease.lease.to_be_bytes());
            if let Some(key_lease) = lease.key_lease {
                options.extend_from_slice(&key_lease.to_be_bytes());
            }
        }
        write_opt(&mut buf, &options);
    }
    buf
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

    /// Builds an update of `zone` with the `records`, with EDNS(0) if a lease is given.
    ///
    /// Owner names equal to the zone or ending with it are compressed, as `nsupdate` does.
    pub(crate) fn update(
        id: u16,
        zone: &str,
        records: &[UpdateRecord],
        lease: Option<Lease>,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&(u16::from(OPCODE_UPDATE) << 11).to_be_bytes());
        buf.extend_from_slice(&[0, 1, 0, 0]);
        buf.extend_from_slice(&(records.len() as u16).to_be_bytes());
        buf.extend_from_slice(&[0, u8::from(lease.is_some())]);
        write_name(&mut buf, zone);
        buf.extend_from_slice(&TYPE_SOA.to_be_bytes());
        buf.extend_from_slice(&CLASS_IN.to_be_bytes());
        for record in records {
            match record.name.strip_suffix(zone) {
                Some(prefix) if prefix.is_empty() || prefix.ends_with('.') => {
                    for label in prefix.split('.').filter(|l| !l.is_empty()) {
                        buf.push(label.len() as u8);
                        buf.extend_from_slice(label.as_bytes());
                    }
                    // pointer to the zone name
                    buf.extend_from_slice(&0xC00Cu16.to_be_bytes());
                }
                _ => write_name(&mut buf, &record.name),
            }
            buf.extend_from_slice(&record.rtype.to_be_bytes());
            buf.extend_from_slice(&record.class.to_be_bytes());
            buf.extend_from_slice(&record.ttl.to_be_bytes());
            buf.extend_from_slice(&(record.rdata.len() as u16).to_be_bytes());
            buf.extend_from_slice(&record.rdata);
        }
        if let Some(lease) = lease {
            let mut options = Vec::new();
            let len: u16 = if lease.key_lease.is_some() { 8 } else { 4 };
            options.extend_from_slice(&OPTION_UPDATE_LEASE.to_be_bytes());
            options.extend_from_slice(&len.to_be_bytes());
            options.extend_from_slice(&lease.lease.to_be_bytes());
            if let Some(key_lease) = lease.key_lease {
                options.extend_from_slice(&key_lease.to_be_bytes());
            }
            write_opt(&mut buf, &options);
        }
        buf
    }

    /// An AAAA record adding `addr` to `name`.
    pub(crate) fn add(name: &str, addr: Ipv6Addr) -> UpdateRecord {
        UpdateRecord {
            name: name.to_string(),
            rtype: TYPE_AAAA,
            class: CLASS_IN,
            ttl: 60,
            rdata: addr.octets().to_vec(),
        }
    }

    /// Deletes the AAAA RRset of `name`.
    pub(crate) fn delete(name: &str) -> UpdateRecord {
        UpdateRecord {
            name: name.to_string(),
            rtype: TYPE_AAAA,
            class: CLASS_ANY,
            ttl: 0,
            rdata: Vec::new(),
        }
    }

    /// The relevant content of a parsed response.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Parsed {
        pub id: u16,
        pub opcode: u8,
        pub rcode: u8,
        pub aa: bool,
        pub tc: bool,
        pub aaaa: Vec<Ipv6Addr>,
        pub answer_types: Vec<u16>,
        pub authority_types: Vec<u16>,
        pub additional_types: Vec<u16>,
        /// The Update Lease option of the OPT record.
        pub lease: Option<Lease>,
    }

    /// Parses a response built by [Response] or [update_response].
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
        let mut lease = None;
        for (section, count) in sections.iter_mut().zip(&counts[1..]) {
            for _ in 0..*count {
                let after_name = skip_name(msg, pos).unwrap().1;
                let rtype = read_u16(msg, after_name).unwrap();
                let rdlen = usize::from(read_u16(msg, after_name + 8).unwrap());
                let rdata = &msg[after_name + 10..after_name + 10 + rdlen];
                if rtype == TYPE_AAAA {
                    aaaa.push(Ipv6Addr::from(<[u8; 16]>::try_from(rdata).unwrap()));
                }
                if rtype == TYPE_OPT {
                    lease = read_lease(rdata).unwrap();
                }
                section.push(rtype);
                pos = after_name + 10 + rdlen;
            }
        }
        assert_eq!(pos, msg.len(), "no trailing bytes");
        let [answer_types, authority_types, additional_types] = sections;
        Parsed {
            id: read_u16(msg, 0).unwrap(),
            opcode: ((flags >> 11) & 0xF) as u8,
            rcode: (flags & 0xF) as u8,
            aa: flags & FLAG_AA != 0,
            tc: flags & 0x0200 != 0,
            aaaa,
            answer_types,
            authority_types,
            additional_types,
            lease,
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

    #[test]
    fn parse_update_with_compressed_names_and_lease() {
        let addr: Ipv6Addr = "fc00::1".parse().unwrap();
        let lease = Lease {
            lease: 3600,
            key_lease: Some(7200),
        };
        let records = [
            delete("xyz-service.kira.internal"),
            add("XYZ-Service.kira.internal", addr),
        ];
        let msg = update(9, "kira.internal", &records, Some(lease));
        let update = Update::parse(&msg).unwrap();
        assert_eq!(update.header.id, 9);
        assert_eq!(update.header.opcode, OPCODE_UPDATE);
        assert_eq!(update.zone.name, "kira.internal");
        assert_eq!(update.zone.qtype, TYPE_SOA);
        assert_eq!(update.prerequisites, 0);
        assert!(update.edns);
        assert_eq!(update.lease, Some(lease));
        // names are lowercased
        assert_eq!(update.updates[1].name, "xyz-service.kira.internal");
        assert_eq!(update.updates[1].rdata, addr.octets());
        assert_eq!(update.updates[0], delete("xyz-service.kira.internal"));
    }

    #[test]
    fn parse_update_errors() {
        let records = [add("a.kira.internal", Ipv6Addr::LOCALHOST)];
        let msg = update(1, "kira.internal", &records, None);
        assert_eq!(
            Update::parse(&msg[..msg.len() - 1]),
            Err(ParseError::Truncated)
        );
        // no zone
        let mut no_zone = msg.clone();
        no_zone[5] = 0;
        assert_eq!(Update::parse(&no_zone), Err(ParseError::Malformed));
        // a pointer pointing forwards
        let mut forward = msg[..HEADER_LEN].to_vec();
        forward.extend_from_slice(&[0xC0, 0x20, 0, 6, 0, 1]);
        assert_eq!(Update::parse(&forward), Err(ParseError::BadName));
        // a lease option of the wrong length
        assert_eq!(read_lease(&[0, 2, 0, 2, 0, 1]), Err(ParseError::Malformed));
        // other options are skipped
        assert_eq!(read_lease(&[0, 10, 0, 1, 7]), Ok(None));
    }

    #[test]
    fn update_response_echoes_zone_and_lease() {
        let lease = Lease {
            lease: 60,
            key_lease: None,
        };
        let records = [add("a.kira.internal", Ipv6Addr::LOCALHOST)];
        let parsed_update =
            Update::parse(&update(5, "kira.internal", &records, Some(lease))).unwrap();
        let parsed = parse_response(&update_response(
            &parsed_update,
            Rcode::NoError,
            Some(lease),
        ));
        assert_eq!(parsed.id, 5);
        assert_eq!(parsed.opcode, OPCODE_UPDATE);
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert_eq!(parsed.additional_types, vec![TYPE_OPT]);
        assert_eq!(parsed.lease, Some(lease));

        // without EDNS(0) there is no OPT record
        let parsed_update = Update::parse(&update(5, "kira.internal", &records, None)).unwrap();
        let parsed = parse_response(&update_response(&parsed_update, Rcode::Refused, None));
        assert_eq!(parsed.rcode, Rcode::Refused as u8);
        assert!(parsed.additional_types.is_empty());
    }
}
