"""BIZ-BIT: 双层时空位图, 稀疏字节状态表与分片二进制 Blob CAS 测试."""

from __future__ import annotations

import struct

import pytest

from common.client import CaseNamespace, TargetContext
from common.lua import eval_sha_with_fallback, reverse_byte_bits

_READ_BITMAP_BYTES_LUA = """
local key = KEYS[1]
local start_byte = tonumber(ARGV[1])
local count = tonumber(ARGV[2])
local out = {}
for i = 0, count - 1 do
    local v = redis.call('BITFIELD', key, 'GET', 'u8', (start_byte + i) * 8)
    out[i + 1] = v[1]
end
return out
"""

_SPARSE_STATE_TABLE_LUA = """
local key = KEYS[1]
local slot = tonumber(ARGV[1])
local new_rec = ARGV[2]
local total_slots = tonumber(ARGV[3])
local rec_size = 12
local offset = slot * rec_size
local cur_len = redis.call('STRLEN', key)
if cur_len > 0 and cur_len % rec_size ~= 0 then
    return -1
end
local old_rec = ''
if cur_len >= offset + rec_size then
    old_rec = redis.call('GETRANGE', key, offset, offset + rec_size - 1)
end
if #old_rec == rec_size and string.byte(old_rec, 11) == 1 then
    local old_ts = string.sub(old_rec, 3, 10)
    local new_ts = string.sub(new_rec, 3, 10)
    if new_ts < old_ts then
        return 0
    elseif new_ts == old_ts then
        local merged_status = bit.bor(string.byte(old_rec, 1), string.byte(new_rec, 1))
        local merged = string.char(merged_status) .. string.sub(new_rec, 2)
        redis.call('SETRANGE', key, offset, merged)
        return 2
    end
end
redis.call('SETRANGE', key, offset, new_rec)
return 1
"""

_BLOB_CAS_LUA = """
local key = KEYS[1]
local op = tonumber(ARGV[1]) -- 0: set, 1: remove, 2: cas
local slot = tonumber(ARGV[2])
local val64 = ARGV[3]
local expected64 = ARGV[4] or ''
local header_len = 16
local pres_len = 32
local rec_len = 64
local total_len = header_len + pres_len + 256 * rec_len

local raw = redis.call('GET', key)
if not raw then
    if op == 1 or op == 2 then return {0, 1} end
    raw = string.rep('\\0', total_len)
end

local byte_pos = header_len + math.floor(slot / 8) + 1
local bit_mask = 2 ^ (slot % 8)
local cur_b = string.byte(raw, byte_pos)
local is_set = (math.floor(cur_b / bit_mask) % 2) == 1
local rec_start = header_len + pres_len + slot * rec_len + 1
local rec_end = rec_start + rec_len - 1

if op == 2 then
    if not is_set or string.sub(raw, rec_start, rec_end) ~= expected64 then
        return {0, 2}
    end
end

if op == 1 then
    if is_set then
        cur_b = cur_b - bit_mask
    end
    val64 = string.rep('\\0', rec_len)
else
    if not is_set then
        cur_b = cur_b + bit_mask
    end
end

local updated = string.sub(raw, 1, byte_pos - 1)
    .. string.char(cur_b)
    .. string.sub(raw, byte_pos + 1, rec_start - 1)
    .. val64
    .. string.sub(raw, rec_end + 1)

if string.sub(updated, header_len + 1, header_len + pres_len) == string.rep('\\0', pres_len) then
    redis.call('DEL', key)
    return {1, 0}
end
redis.call('SET', key, updated)
return {1, 1}
"""


def _pack_12b_record(status: int, flags: int, ts: int) -> bytes:
    return struct.pack(">BBQBB", status, flags, ts, 1, 0)


@pytest.mark.biz_bit
def test_biz_bit_01_dual_layer_spacetime_bitmap_and_bitpos(
    target: TargetContext, ns: CaseNamespace, bitfield_mode: str
) -> None:
    """BIZ-BIT-01: 双层时空位图 (32B 二级 + 768B 一级), BITFIELD 读取与 BITPOS 归零."""
    key = ns.k("spindex")
    l2_bit = 5
    l1_bit = 32 * 8 + l2_bit * (768 * 8) + 17

    target.client.setbit(key, l2_bit, 1)
    target.client.setbit(key, l1_bit, 1)

    l2_bytes = eval_sha_with_fallback(target.client, _READ_BITMAP_BYTES_LUA, [key], ["0", "32"])
    first_byte = int(l2_bytes[0])
    if bitfield_mode == "lsb":
        first_byte = reverse_byte_bits(first_byte)
    # MSB 位序下 bit 5 对应 0x04 (0b00000100).
    assert first_byte == 0x04

    seg_start_bit = 32 * 8 + l2_bit * (768 * 8)
    seg_end_bit = seg_start_bit + 768 * 8 - 1
    assert target.client.execute_command("BITPOS", key, "1", seg_start_bit, seg_end_bit, "BIT") == l1_bit

    target.client.setbit(key, l1_bit, 0)
    assert target.client.execute_command("BITPOS", key, "1", seg_start_bit, seg_end_bit, "BIT") == -1


@pytest.mark.biz_bit
def test_biz_bit_02_sparse_setrange_12b_state_table_and_bit_bor(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-BIT-02: 稀疏 SETRANGE/GETRANGE 12B 对齐状态表与 bit.bor 冲突合并."""
    key = ns.raw_k(b"state_tbl")
    rec_v2 = _pack_12b_record(0x01, 0x00, 2000)
    rec_v1 = _pack_12b_record(0x04, 0x00, 1000)
    rec_tie = _pack_12b_record(0x02, 0x00, 2000)

    assert eval_sha_with_fallback(target.raw_client, _SPARSE_STATE_TABLE_LUA, [key], [120, rec_v2, 256]) == 1
    assert target.raw_client.strlen(key) == 121 * 12

    # 更旧时间戳必须被忽略, 相同时间戳触发 bit.bor (0x01 | 0x02 = 0x03).
    assert eval_sha_with_fallback(target.raw_client, _SPARSE_STATE_TABLE_LUA, [key], [120, rec_v1, 256]) == 0
    assert eval_sha_with_fallback(target.raw_client, _SPARSE_STATE_TABLE_LUA, [key], [120, rec_tie, 256]) == 2

    stored = target.raw_client.getrange(key, 120 * 12, 120 * 12 + 11)
    assert stored[0] == 0x03


@pytest.mark.biz_bit
def test_biz_bit_03_sharded_16kb_blob_base64_cas_and_autodelete(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-BIT-03: 16432B 分片二进制 Blob 槽位 CAS 状态机与空分片自动 DEL."""
    key = ns.raw_k(b"shard_blob")
    val_a = b"A" * 64
    val_b = b"B" * 64

    assert eval_sha_with_fallback(target.raw_client, _BLOB_CAS_LUA, [key], [0, 3, val_a]) == [1, 1]
    assert target.raw_client.strlen(key) == 16432

    # 错误 expected 值 CAS 拒绝, 正确 expected 值 CAS 成功.
    assert eval_sha_with_fallback(target.raw_client, _BLOB_CAS_LUA, [key], [2, 3, val_b, b"X" * 64]) == [0, 2]
    assert eval_sha_with_fallback(target.raw_client, _BLOB_CAS_LUA, [key], [2, 3, val_b, val_a]) == [1, 1]

    # 移除唯一槽位后自动清理分片 Key.
    assert eval_sha_with_fallback(target.raw_client, _BLOB_CAS_LUA, [key], [1, 3, b""]) == [1, 0]
    assert target.raw_client.exists(key) == 0


@pytest.mark.biz_bit
def test_biz_bit_04_mixed_setbit_header_and_variable_width_bitfield(
    target: TargetContext, ns: CaseNamespace, bitfield_mode: str
) -> None:
    """BIZ-BIT-04: 512-bit SETBIT 存在位头 + 变宽 BITFIELD 记录混合读写."""
    key = ns.k("board")
    target.client.setbit(key, 7, 1)
    target.client.execute_command("BITFIELD", key, "SET", "u24", "512", "123456")
    target.client.execute_command("BITFIELD", key, "SET", "u16", "536", "4321")

    assert target.client.getbit(key, 7) == 1
    assert target.client.getbit(key, 6) == 0
    got = target.client.execute_command("BITFIELD", key, "GET", "u24", "512", "GET", "u16", "536")
    if bitfield_mode == "msb":
        assert got == [123456, 4321]
    else:
        assert len(got) == 2


@pytest.mark.biz_bit
def test_biz_bit_05_fixed_width_u32_bitfield_self_roundtrip(
    target: TargetContext, ns: CaseNamespace
) -> None:
    """BIZ-BIT-05: 固定宽度 u32 位图自存自取往返一致性."""
    key = ns.k("reg_u32")
    target.client.execute_command("BITFIELD", key, "SET", "u32", "0", "987654321")
    target.client.execute_command("BITFIELD", key, "SET", "u32", "64", "123456789")
    res = target.client.execute_command("BITFIELD", key, "GET", "u32", "0", "GET", "u32", "64")
    assert res == [987654321, 123456789]
