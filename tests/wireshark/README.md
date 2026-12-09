# Wireshark Dissector

`r2kad.lua` dissects the R²/KAD protocol messages of KIRA.

It decodes the binrw message format that kirad uses by default
(`kira-lib/src/format/binrw.rs`): the common header and all TLV objects
(source route, not-via list, contact list, rtable request, rtable,
rtable update info, error data and the DHT store/fetch data).
Other message formats (`format-cbor`, `format-mp`, `format-json`) are not decoded.

## Installation

1. Copy `r2kad.lua` to `~/.local/lib/wireshark/plugins`.
   If the directory doesn't exist create it.
   Remove an older `r2kad-cbor.lua` from there, both register the same port.
2. Restart Wireshark.

For a single run, `tshark -X lua_script:tests/wireshark/r2kad.lua -r capture.pcap`
loads it without installing it.

## Usage

Open your captured traffic file. The R²/KAD protocol is detected on UDP port
19219. For another port set *Edit → Preferences → Protocols → R2KAD → UDP port*,
or rely on the heuristic, which recognizes binrw messages on any UDP port
(version 0, a known message type and a message length equal to the datagram).

The info column shows the message type, short source and destination IDs
(leading zeros stripped) and the key content, e.g.
`Error fa → fb (Segment Failure 42 ↔ 44, SR 1/1)`.

Some display filters:

| Filter | Matches |
| --- | --- |
| `r2kad.type == 0x09` | FindNodeReq |
| `r2kad.node == 00000000000000000000000000fa` | messages from or to a node |
| `r2kad.sr.hop == …` | messages whose source route contains a node |
| `r2kad.contact.id == …` | contacts in contact lists and rtables |
| `r2kad.contact.action == 3` | Unreachable route updates |
| `r2kad.error.kind` | Error messages |
| `r2kad.dht.handle == …` | DHT store/fetch for a handle |
| `_ws.expert.group == "Malformed"` | messages the dissector could not parse |
