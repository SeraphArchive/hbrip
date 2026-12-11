"""Generated format inputs: crypto layers and typed rows without game payloads."""
import gzip
import hashlib
import struct

import brotli
from Crypto.Cipher import AES
from Crypto.Hash import SHA1
from Crypto.Protocol.KDF import PBKDF2
from Crypto.Util.Padding import pad
import pytest

from hbrip_worker import masterbin


def _encrypt(payload, key):
    salt = bytes(range(16))
    material = PBKDF2(hashlib.sha256(key).digest(), salt, dkLen=48,
                      count=10, hmac_hash_module=SHA1)
    ciphertext = AES.new(material[:32], AES.MODE_CBC, material[32:]).encrypt(
        pad(bytes(16) + payload, 16))
    return ciphertext[:16] + salt + ciphertext[16:]


def _pack(payload, *, inner=True):
    body = _encrypt(brotli.compress(payload), masterbin._INNER_KEY) if inner else payload
    return _encrypt(gzip.compress(body, mtime=0), masterbin._OUTER_KEY)


def test_full_chain_typed_row(monkeypatch):
    fields = [["id", "int"], ["name", "string"], ["rate", "float"],
              ["enabled", "bool"], ["ids", "int[]"], ["optional", "string"],
              ["kind", "SampleEnum"]]
    schema = {"classes": {
        "MasterSyntheticList": {"gen": "Object", "fields": [["items", "MasterSynthetic[]"]]},
        "MasterSynthetic": {"gen": "VersionTolerant", "fields": fields}}, "enums": ["SampleEnum"]}
    monkeypatch.setattr(masterbin, "_schema", lambda: schema)
    text = "合成 sample".encode("utf-16le")
    values = [struct.pack("<i", -7), struct.pack("<i", len(text) // 2) + text,
              struct.pack("<f", -1.25), b"\x01", struct.pack("<iii", 2, 3, -9),
              struct.pack("<i", -1), struct.pack("<i", 2)]
    row = bytes([len(values), *(len(value) for value in values)]) + b"".join(values)
    payload = b"\x01" + struct.pack("<i", 1) + row
    raw = _pack(payload)
    assert masterbin.unpack_memorypack(raw) == payload
    assert masterbin.unpack_to_obj(raw, "MasterSynthetic") == {"items": [{
        "id": -7, "name": "合成 sample", "rate": -1.25, "enabled": True,
        "ids": [3, -9], "optional": None, "kind": 2}]}


def test_empty_table_uses_shipped_schema():
    raw = _pack(b"\x01\x00\x00\x00\x00", inner=False)
    assert masterbin.unpack_to_obj(raw, "MasterAccessoryLevel") == {"items": []}


def test_new_home_bgm_table_uses_shipped_fields_and_enum():
    def string(text):
        encoded = text.encode("utf-16le")
        return struct.pack("<i", len(encoded) // 2) + encoded

    values = [struct.pack("<q", 42), string("SyntheticBgm"), string("合成"),
              string("Generated"), string("music"), struct.pack("<i", 1),
              struct.pack("<i", 7), string(""), b"\x01", string(""),
              string(""), struct.pack("<i", 0), string("test"), string("icon")]
    row = bytes([len(values), *(len(value) for value in values)]) + b"".join(values)
    payload = b"\x01" + struct.pack("<i", 1) + row
    assert masterbin.unpack_to_obj(_pack(payload), "MasterHomeBgm") == {"items": [{
        "id": 42, "label": "SyntheticBgm", "name": "合成", "artistName": "Generated",
        "bgmLabel": "music", "category": 1, "order": 7, "chapterLabel": "",
        "isDefault": True, "unlockCondition": "", "requiredItemLabel": "",
        "requiredItemNum": 0, "releaseLabel": "test", "artistIconImagePath": "icon"}]}


def test_unknown_schema_preserves_decrypted_payload():
    payload = b"synthetic legacy payload " * 4
    raw = _pack(payload, inner=False)
    assert masterbin.unpack_payload(raw) == payload
    with pytest.raises(KeyError):
        masterbin.unpack_to_obj(_pack(b"\x01\x00\x00\x00\x00"), "MasterSyntheticMissing")


def test_corrupt_outer_layer_fails():
    raw = bytearray(_pack(b"synthetic payload"))
    raw[-1] ^= 0x55
    with pytest.raises(Exception):
        masterbin.unpack(bytes(raw))
