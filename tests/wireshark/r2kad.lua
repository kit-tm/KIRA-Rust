-- Wireshark dissector for the R²/KAD protocol of KIRA.
--
-- Decodes the binrw message format (the default of kirad, see
-- kira-lib/src/format/binrw.rs): a 55 byte common header followed by
-- TLV objects (type u8, length u16, all fields big endian).

local r2kad = Proto("r2kad", "R²/KAD Protocol")

local NODE_ID_SIZE = 14
local HEADER_LEN = 55
local DEFAULT_PORT = 19219

-- ============ Value strings ============

local msg_types = {
	[0x01] = "ULNHello",
	[0x03] = "ULNDiscReq",
	[0x04] = "ULNDiscRsp",
	[0x09] = "FindNodeReq",
	[0x0a] = "FindNodeRsp",
	[0x0b] = "QueryRouteReq",
	[0x0c] = "QueryRouteRsp",
	[0x11] = "UpdateRouteReq",
	[0x21] = "ProbeReq",
	[0x22] = "ProbeRsp",
	[0x70] = "Error",
	[0x81] = "PathSetupReq",
	[0x82] = "PathSetupRsp",
	[0x83] = "PathTeardownReq",
	[0xa1] = "StoreReq",
	[0xa2] = "StoreRsp",
	[0xa3] = "FetchReq",
	[0xa4] = "FetchRsp",
}

local obj_types = {
	[0x01] = "Source Route",
	[0x02] = "NotVia List",
	[0x03] = "Contact List",
	[0x04] = "RTable Request",
	[0x05] = "RTable",
	[0x06] = "RTable Update Info",
	[0x07] = "Error Data",
	[0x80] = "Store Req Data",
	[0x81] = "Store Rsp Data",
	[0x82] = "Fetch Req Data",
	[0x83] = "Fetch Rsp Data",
}

local rtable_req_types = {
	[0x00] = "None",
	[0x01] = "Contacts Only",
	[0x02] = "Overlay Neighbors",
	[0x03] = "Overlay Neighbors Source",
	[0x04] = "ULN Vicinity",
}

local route_update_actions = {
	[0x00] = "Announce",
	[0x01] = "Withdraw",
	[0x02] = "Change",
	[0x03] = "Unreachable",
}

local error_kinds = {
	[0x05] = "Segment Failure",
	[0x0a] = "Dead End",
	[0x0b] = "Route Failure Wrong Hop",
}

local store_status = {
	[0x00] = "Created",
	[0x01] = "Inserted",
	[0x02] = "Updated",
}

local fetch_status = {
	[0x00] = "OK",
	[0x01] = "Not Found",
}

-- ============ Fields ============

local f = {
	-- common header
	version = ProtoField.uint8("r2kad.version", "Version", base.DEC),
	type = ProtoField.uint8("r2kad.type", "Message Type", base.HEX, msg_types),
	flags = ProtoField.uint8("r2kad.flags", "Flags", base.HEX),
	flag_exact = ProtoField.bool("r2kad.flags.exact", "Exact", 8, nil, 0x01),
	flag_endsystem = ProtoField.bool("r2kad.flags.endsystem", "End System", 8, nil, 0x04),
	flag_diagnostic = ProtoField.bool("r2kad.flags.diagnostic", "Diagnostic", 8, nil, 0x40),
	length = ProtoField.uint16("r2kad.length", "Message Length", base.DEC),
	dst = ProtoField.bytes("r2kad.dst", "Destination ID"),
	src = ProtoField.bytes("r2kad.src", "Source ID"),
	node = ProtoField.bytes("r2kad.node", "Node ID (src or dst)"),
	domain = ProtoField.uint64("r2kad.domain", "Domain ID", base.HEX),
	msg_id = ProtoField.uint64("r2kad.msg_id", "Message ID", base.HEX),
	ssn = ProtoField.uint32("r2kad.ssn", "State Sequence Number", base.DEC),
	degree = ProtoField.uint16("r2kad.degree", "Source Node Degree", base.DEC),

	-- object header
	obj_type = ProtoField.uint8("r2kad.obj.type", "Object Type", base.HEX, obj_types),
	obj_len = ProtoField.uint16("r2kad.obj.length", "Object Length", base.DEC),
	obj_data = ProtoField.bytes("r2kad.obj.data", "Object Data"),

	-- source route
	sr_index = ProtoField.uint16("r2kad.sr.index", "Index (current hop)", base.DEC),
	sr_hop = ProtoField.bytes("r2kad.sr.hop", "Hop"),

	-- not-via list
	nv_first = ProtoField.bytes("r2kad.notvia.first", "Link First"),
	nv_second = ProtoField.bytes("r2kad.notvia.second", "Link Second"),
	nv_age = ProtoField.uint32("r2kad.notvia.age", "Age (ms)", base.DEC),

	-- contacts (contact list, rtable, rtable update info)
	c_id = ProtoField.bytes("r2kad.contact.id", "Contact ID"),
	c_path_len = ProtoField.uint16("r2kad.contact.path_len", "Path Length", base.DEC),
	c_path_hop = ProtoField.bytes("r2kad.contact.path_hop", "Path Hop"),
	c_ssn = ProtoField.uint32("r2kad.contact.ssn", "State Sequence Number", base.DEC),
	c_age = ProtoField.uint32("r2kad.contact.age", "Info Age (ms)", base.DEC),
	c_degree = ProtoField.uint16("r2kad.contact.degree", "Node Degree", base.DEC),
	c_action = ProtoField.uint8("r2kad.contact.action", "Route Update Action", base.HEX, route_update_actions),

	-- rtable request
	rr_type = ProtoField.uint8("r2kad.rtreq.type", "Request Type", base.HEX, rtable_req_types),
	rr_radius = ProtoField.uint8("r2kad.rtreq.radius", "Radius", base.DEC),

	-- error data
	err_kind = ProtoField.uint8("r2kad.error.kind", "Error Kind", base.HEX, error_kinds),
	err_source = ProtoField.bytes("r2kad.error.source", "Reporting Node"),
	err_first = ProtoField.bytes("r2kad.error.link_first", "Link First"),
	err_second = ProtoField.bytes("r2kad.error.link_second", "Link Second"),

	-- DHT
	handle = ProtoField.bytes("r2kad.dht.handle", "Handle"),
	data_len = ProtoField.uint16("r2kad.dht.data_len", "Data Length", base.DEC),
	data = ProtoField.bytes("r2kad.dht.data", "Data"),
	last_accessed = ProtoField.uint64("r2kad.dht.last_accessed", "Last Accessed Age (ms)", base.DEC),
	store_status = ProtoField.uint8("r2kad.dht.store_status", "Store Status", base.HEX, store_status),
	fetch_status = ProtoField.uint8("r2kad.dht.fetch_status", "Fetch Status", base.HEX, fetch_status),
	value_count = ProtoField.uint16("r2kad.dht.value_count", "Value Count", base.DEC),
	value_len = ProtoField.uint16("r2kad.dht.value_len", "Value Length", base.DEC),
	value = ProtoField.bytes("r2kad.dht.value", "Value"),
}

local field_list = {}
for _, field in pairs(f) do
	table.insert(field_list, field)
end
r2kad.fields = field_list

local ef_malformed = ProtoExpert.new("r2kad.malformed", "Malformed R²/KAD message",
	expert.group.MALFORMED, expert.severity.ERROR)
local ef_unknown = ProtoExpert.new("r2kad.unknown", "Unknown value",
	expert.group.UNDECODED, expert.severity.WARN)
r2kad.experts = { ef_malformed, ef_unknown }

-- ============ Preferences ============

r2kad.prefs.port = Pref.uint("UDP port", DEFAULT_PORT, "UDP port of the R²/KAD protocol")

-- ============ Helpers ============

-- full NodeId as kirad prints it (28 hex digits)
local function nid_str(range)
	return range:bytes():tohex():lower()
end

-- short NodeId for the info column and tree summaries
local function nid_short(range)
	local s = nid_str(range)
	if s == string.rep("f", NODE_ID_SIZE * 2) then
		return "ALL_NODES"
	end
	-- strip leading zeros, like small test IDs (e.g. 0x...0a1)
	local stripped = s:gsub("^0+", "")
	if stripped == "" then
		return "0"
	end
	if #stripped <= 8 then
		return stripped
	end
	return s:sub(1, 8) .. "…"
end

local function add_nid(tree, field, range, label)
	return tree:add(field, range):set_text(label .. ": " .. nid_str(range))
end

local function age_str(raw)
	if raw == 0xffffffff then
		return "unknown"
	end
	return string.format("%d ms", raw)
end

-- not-via ages are saturated, not reserved for "unknown"
local function notvia_age_str(raw)
	if raw == 0xffffffff then
		return ">= 4294967295 ms"
	end
	return string.format("%d ms", raw)
end

local function plural(n, word)
	return string.format("%d %s%s", n, word, n == 1 and "" or "s")
end

local function degree_str(raw)
	if raw == 0 or raw == 0xffff then
		return "unknown"
	end
	return tostring(raw)
end

local function ssn_str(raw)
	if raw == 0 or raw == 0xffffffff then
		return string.format("invalid (%d)", raw)
	end
	return tostring(raw)
end

local function malformed(tree, msg)
	tree:add_proto_expert_info(ef_malformed, msg)
end

-- ============ Object dissectors ============
-- Each gets the tvb range of the object value (without the 3 byte header).

local function dissect_source_route(v, tree, info)
	local len = v:len()
	if len < 2 or (len - 2) % NODE_ID_SIZE ~= 0 then
		malformed(tree, "source route has invalid length " .. len)
		return
	end
	local index = v(0, 2):uint()
	tree:add(f.sr_index, v(0, 2))
	local hops = (len - 2) // NODE_ID_SIZE
	if hops < 2 then
		malformed(tree, "source route needs at least 2 hops")
	end
	local names = {}
	for i = 0, hops - 1 do
		local r = v(2 + i * NODE_ID_SIZE, NODE_ID_SIZE)
		local label = string.format("Hop %d", i)
		if i == 0 then
			label = label .. " (source)"
		end
		if i == index then
			label = label .. " (current)"
		end
		add_nid(tree, f.sr_hop, r, label)
		local n = nid_short(r)
		if i == index then
			n = "[" .. n .. "]"
		end
		table.insert(names, n)
	end
	if index < 1 or index >= hops then
		malformed(tree, "source route index out of range")
	end
	tree:append_text(string.format(", %d hops, index %d: %s", hops, index, table.concat(names, " → ")))
	info.sr = string.format("SR %d/%d", index, hops - 1)
end

local function dissect_notvia(v, tree)
	local len = v:len()
	local entry_len = 2 * NODE_ID_SIZE + 4
	if len % entry_len ~= 0 then
		malformed(tree, "not-via list has invalid length " .. len)
		return
	end
	local n = len // entry_len
	for i = 0, n - 1 do
		local e = v(i * entry_len, entry_len)
		local first, second, age = e(0, NODE_ID_SIZE), e(NODE_ID_SIZE, NODE_ID_SIZE), e(2 * NODE_ID_SIZE, 4)
		local st = tree:add(r2kad, e, string.format("Not via %s ↔ %s, age %s",
			nid_short(first), nid_short(second), notvia_age_str(age:uint())))
		add_nid(st, f.nv_first, first, "Link First")
		add_nid(st, f.nv_second, second, "Link Second")
		st:add(f.nv_age, age):append_text(age:uint() == 0xffffffff and " (saturated)" or "")
	end
	tree:append_text(", " .. plural(n, "entry"):gsub("entrys", "entries"))
end

-- adds ssn/age/degree of a contact at offset off of range e, returns summary
local function add_contact_tail(st, e, off)
	local ssn, age, deg = e(off, 4), e(off + 4, 4), e(off + 8, 2)
	st:add(f.c_ssn, ssn):append_text(ssn:uint() == 0 and " (invalid)" or "")
	st:add(f.c_age, age):append_text(age:uint() == 0xffffffff and " (unknown)" or "")
	st:add(f.c_degree, deg):append_text(
		(deg:uint() == 0 or deg:uint() == 0xffff) and " (unknown)" or "")
	return string.format("ssn %s, age %s, degree %s",
		ssn_str(ssn:uint()), age_str(age:uint()), degree_str(deg:uint()))
end

local function dissect_contact_list(v, tree, info)
	local len = v:len()
	local entry_len = NODE_ID_SIZE + 4 + 4 + 2
	if len % entry_len ~= 0 then
		malformed(tree, "contact list has invalid length " .. len)
		return
	end
	local n = len // entry_len
	for i = 0, n - 1 do
		local e = v(i * entry_len, entry_len)
		local id = e(0, NODE_ID_SIZE)
		local st = tree:add(r2kad, e, "Contact " .. nid_short(id))
		add_nid(st, f.c_id, id, "Contact ID")
		st:append_text(", " .. add_contact_tail(st, e, NODE_ID_SIZE))
	end
	tree:append_text(", " .. plural(n, "contact"))
	info.contacts = n
end

-- RTable and RTable Update Info share their entry layout, the latter with
-- a trailing route update action byte
local function dissect_rtable(v, tree, info, with_action)
	local len = v:len()
	local off = 0
	local n = 0
	local fixed = NODE_ID_SIZE + 2 + 4 + 4 + 2 + (with_action and 1 or 0)
	while off < len do
		if len - off < fixed then
			malformed(tree, string.format("rtable entry truncated (%d bytes left)", len - off))
			return
		end
		local path_len = v(off + NODE_ID_SIZE, 2):uint()
		local entry_len = fixed + path_len * NODE_ID_SIZE
		if len - off < entry_len then
			malformed(tree, string.format("rtable entry needs %d bytes, %d left", entry_len, len - off))
			return
		end
		local e = v(off, entry_len)
		local id = e(0, NODE_ID_SIZE)
		local st = tree:add(r2kad, e, "Contact " .. nid_short(id))
		add_nid(st, f.c_id, id, "Contact ID")
		st:add(f.c_path_len, e(NODE_ID_SIZE, 2))
		local hops = {}
		local last
		for h = 0, path_len - 1 do
			local r = e(NODE_ID_SIZE + 2 + h * NODE_ID_SIZE, NODE_ID_SIZE)
			add_nid(st, f.c_path_hop, r, string.format("Path Hop %d", h))
			table.insert(hops, nid_short(r))
			last = r
		end
		if last ~= nil and nid_str(last) ~= nid_str(id) then
			st:add_proto_expert_info(ef_malformed, "path does not end at the contact")
		end
		local tail_off = NODE_ID_SIZE + 2 + path_len * NODE_ID_SIZE
		local summary = add_contact_tail(st, e, tail_off)
		if with_action then
			local a = e(tail_off + 10, 1)
			st:add(f.c_action, a)
			st:append_text(" " .. (route_update_actions[a:uint()] or string.format("action 0x%02x", a:uint())))
		end
		st:append_text(string.format(", path %s, %s", table.concat(hops, " → "), summary))
		off = off + entry_len
		n = n + 1
	end
	tree:append_text(", " .. plural(n, "contact"))
	info.contacts = n
end

local function dissect_rtable_request(v, tree, info)
	if v:len() ~= 2 then
		malformed(tree, "rtable request must be 2 bytes")
		return
	end
	tree:add(f.rr_type, v(0, 1))
	tree:add(f.rr_radius, v(1, 1))
	local t = rtable_req_types[v(0, 1):uint()] or string.format("0x%02x", v(0, 1):uint())
	tree:append_text(string.format(", %s, radius %d", t, v(1, 1):uint()))
	info.rtreq = string.format("%s r=%d", t, v(1, 1):uint())
end

local function dissect_error_data(v, tree, info)
	if v:len() < 1 then
		malformed(tree, "error data is empty")
		return
	end
	local kind = v(0, 1):uint()
	tree:add(f.err_kind, v(0, 1))
	local name = error_kinds[kind]
	if name == nil then
		tree:add_proto_expert_info(ef_unknown, string.format("unknown error kind 0x%02x", kind))
		name = string.format("0x%02x", kind)
	end
	info.error = name
	tree:append_text(", " .. name)
	if kind == 0x0a then
		if v:len() ~= 1 then
			malformed(tree, "dead end error data must be 1 byte")
		end
	elseif kind == 0x05 or kind == 0x0b then
		if v:len() ~= 1 + 3 * NODE_ID_SIZE then
			malformed(tree, "error data has invalid length " .. v:len())
			return
		end
		local src = v(1, NODE_ID_SIZE)
		local a, b = v(1 + NODE_ID_SIZE, NODE_ID_SIZE), v(1 + 2 * NODE_ID_SIZE, NODE_ID_SIZE)
		add_nid(tree, f.err_source, src, "Reporting Node")
		add_nid(tree, f.err_first, a, "Link First")
		add_nid(tree, f.err_second, b, "Link Second")
		local link = nid_short(a) .. " ↔ " .. nid_short(b)
		tree:append_text(" " .. link .. " (reported by " .. nid_short(src) .. ")")
		info.error = name .. " " .. link
	end
end

local function dissect_store_req(v, tree, info)
	local len = v:len()
	if len < NODE_ID_SIZE + 2 then
		malformed(tree, "store req data too short")
		return
	end
	local handle = v(0, NODE_ID_SIZE)
	add_nid(tree, f.handle, handle, "Handle")
	local dlen = v(NODE_ID_SIZE, 2):uint()
	tree:add(f.data_len, v(NODE_ID_SIZE, 2))
	local min_len = NODE_ID_SIZE + 2 + dlen
	if len ~= min_len and len ~= min_len + 8 then
		malformed(tree, string.format("store req data length %d, expected %d or %d", len, min_len, min_len + 8))
		return
	end
	if dlen > 0 then
		tree:add(f.data, v(NODE_ID_SIZE + 2, dlen))
	end
	if len == min_len + 8 then
		tree:add(f.last_accessed, v(min_len, 8))
	end
	tree:append_text(string.format(", handle %s, %d bytes", nid_short(handle), dlen))
	info.dht = "handle " .. nid_short(handle)
end

local function dissect_store_rsp(v, tree, info)
	if v:len() ~= 1 then
		malformed(tree, "store rsp data must be 1 byte")
		return
	end
	tree:add(f.store_status, v(0, 1))
	local s = store_status[v(0, 1):uint()] or string.format("0x%02x", v(0, 1):uint())
	tree:append_text(", " .. s)
	info.dht = s
end

local function dissect_fetch_req(v, tree, info)
	if v:len() ~= NODE_ID_SIZE then
		malformed(tree, "fetch req data must be " .. NODE_ID_SIZE .. " bytes")
		return
	end
	add_nid(tree, f.handle, v(0, NODE_ID_SIZE), "Handle")
	tree:append_text(", handle " .. nid_short(v(0, NODE_ID_SIZE)))
	info.dht = "handle " .. nid_short(v(0, NODE_ID_SIZE))
end

local function dissect_fetch_rsp(v, tree, info)
	local len = v:len()
	if len < 1 then
		malformed(tree, "fetch rsp data is empty")
		return
	end
	local status = v(0, 1):uint()
	tree:add(f.fetch_status, v(0, 1))
	if status == 0x01 then
		tree:append_text(", Not Found")
		info.dht = "Not Found"
		return
	elseif status ~= 0x00 then
		malformed(tree, string.format("invalid fetch status 0x%02x", status))
		return
	end
	if len < 3 then
		malformed(tree, "fetch rsp data too short")
		return
	end
	local count = v(1, 2):uint()
	tree:add(f.value_count, v(1, 2))
	local off = 3
	for i = 1, count do
		if len - off < 2 then
			malformed(tree, "fetch rsp value truncated")
			return
		end
		local vlen = v(off, 2):uint()
		if len - off - 2 < vlen then
			malformed(tree, "fetch rsp value exceeds object")
			return
		end
		local st = tree:add(r2kad, v(off, 2 + vlen), string.format("Value %d (%s)", i, plural(vlen, "byte")))
		st:add(f.value_len, v(off, 2))
		if vlen > 0 then
			st:add(f.value, v(off + 2, vlen))
		end
		off = off + 2 + vlen
	end
	if off ~= len then
		malformed(tree, "fetch rsp data has trailing bytes")
	end
	tree:append_text(", OK, " .. plural(count, "value"))
	info.dht = plural(count, "value")
end

local object_dissectors = {
	[0x01] = dissect_source_route,
	[0x02] = dissect_notvia,
	[0x03] = dissect_contact_list,
	[0x04] = dissect_rtable_request,
	[0x05] = function(v, t, i) dissect_rtable(v, t, i, false) end,
	[0x06] = function(v, t, i) dissect_rtable(v, t, i, true) end,
	[0x07] = dissect_error_data,
	[0x80] = dissect_store_req,
	[0x81] = dissect_store_rsp,
	[0x82] = dissect_fetch_req,
	[0x83] = dissect_fetch_rsp,
}

-- ============ Message dissector ============

local function dissect_binrw(buffer, pinfo, tree)
	local buf_len = buffer:len()
	if buf_len < HEADER_LEN then
		return 0
	end

	pinfo.cols.protocol = "R²/KAD"

	local msg_len = buffer(3, 2):uint()
	local pdu_len = math.min(math.max(msg_len, HEADER_LEN), buf_len)
	local root = tree:add(r2kad, buffer(0, pdu_len))

	local mtype = buffer(1, 1):uint()
	local mname = msg_types[mtype] or string.format("Unknown(0x%02x)", mtype)

	-- common header
	local h = root:add(r2kad, buffer(0, HEADER_LEN), "Common Header")
	h:add(f.version, buffer(0, 1))
	local ti = h:add(f.type, buffer(1, 1))
	if msg_types[mtype] == nil then
		ti:add_proto_expert_info(ef_unknown, string.format("unknown message type 0x%02x", mtype))
	end
	local fl = h:add(f.flags, buffer(2, 1))
	fl:add(f.flag_exact, buffer(2, 1))
	fl:add(f.flag_endsystem, buffer(2, 1))
	fl:add(f.flag_diagnostic, buffer(2, 1))
	local li = h:add(f.length, buffer(3, 2))
	if msg_len < HEADER_LEN or msg_len > buf_len then
		li:add_proto_expert_info(ef_malformed,
			string.format("message length %d, datagram has %d bytes", msg_len, buf_len))
	end
	local dst, src = buffer(5, NODE_ID_SIZE), buffer(19, NODE_ID_SIZE)
	add_nid(h, f.dst, dst, "Destination ID")
	add_nid(h, f.src, src, "Source ID")
	h:add(f.node, dst):set_hidden()
	h:add(f.node, src):set_hidden()
	h:add(f.domain, buffer(33, 8))
	h:add(f.msg_id, buffer(41, 8))
	local ssn = buffer(49, 4):uint()
	h:add(f.ssn, buffer(49, 4)):append_text((ssn == 0 or ssn == 0xffffffff) and " (invalid)" or "")
	h:add(f.degree, buffer(53, 2))

	-- objects
	local info = {}
	local off = HEADER_LEN
	while off < pdu_len do
		if pdu_len - off < 3 then
			malformed(root, "truncated object header")
			break
		end
		local otype = buffer(off, 1):uint()
		local olen = buffer(off + 1, 2):uint()
		local oname = obj_types[otype] or string.format("Unknown Object 0x%02x", otype)
		if off + 3 + olen > pdu_len then
			local ot = root:add(r2kad, buffer(off, pdu_len - off), oname)
			ot:add(f.obj_type, buffer(off, 1))
			ot:add(f.obj_len, buffer(off + 1, 2))
			malformed(ot, string.format("object length %d exceeds message", olen))
			break
		end
		local ot = root:add(r2kad, buffer(off, 3 + olen), oname)
		ot:add(f.obj_type, buffer(off, 1))
		ot:add(f.obj_len, buffer(off + 1, 2))
		local d = object_dissectors[otype]
		if olen > 0 then
			local v = buffer(off + 3, olen)
			if d ~= nil then
				d(v, ot, info)
			else
				ot:add(f.obj_data, v)
				ot:add_proto_expert_info(ef_unknown, string.format("unknown object type 0x%02x", otype))
			end
		elseif d ~= nil then
			d(buffer(off + 3, 0), ot, info)
		end
		off = off + 3 + olen
	end
	if pdu_len < buf_len then
		malformed(root, string.format("%d trailing bytes after message", buf_len - pdu_len))
	end

	-- summary
	local summary = string.format("%s %s → %s", mname, nid_short(src), nid_short(dst))
	local extras = {}
	for _, k in ipairs({ "error", "rtreq", "dht" }) do
		if info[k] then
			table.insert(extras, info[k])
		end
	end
	if info.contacts then
		table.insert(extras, plural(info.contacts, "contact"))
	end
	if info.sr then
		table.insert(extras, info.sr)
	end
	if #extras > 0 then
		summary = summary .. " (" .. table.concat(extras, ", ") .. ")"
	end
	root:append_text(", " .. summary)
	pinfo.cols.info:set(summary)
	return pdu_len
end

function r2kad.dissector(buffer, pinfo, tree)
	return dissect_binrw(buffer, pinfo, tree)
end

-- Heuristic for captures with a non-default port: version 0, a known
-- message type and a message length that equals the datagram length.
local function heuristic(buffer, pinfo, tree)
	if buffer:len() < HEADER_LEN then
		return false
	end
	if buffer(0, 1):uint() ~= 0 or msg_types[buffer(1, 1):uint()] == nil then
		return false
	end
	if buffer(3, 2):uint() ~= buffer:len() then
		return false
	end
	dissect_binrw(buffer, pinfo, tree)
	return true
end

local udp_table = DissectorTable.get("udp.port")
local current_port = DEFAULT_PORT
udp_table:add(current_port, r2kad)
r2kad:register_heuristic("udp", heuristic)

function r2kad.prefs_changed()
	if current_port ~= r2kad.prefs.port then
		udp_table:remove(current_port, r2kad)
		current_port = r2kad.prefs.port
		udp_table:add(current_port, r2kad)
	end
end
