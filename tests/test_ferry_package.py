# -*- coding: utf-8 -*-
"""摆渡包格式单元测试：正常往返，以及截断、位翻转、重算校验和的篡改、换包头、改名、口令不符都能被检出。"""
import hashlib
import json
import unittest

from common.ferry_package import KIND_CONFIG, KIND_SUBMISSION, PackageRejected, build_package, open_package

PASSPHRASE = "unit-test-passphrase"


class FerryPackageTests(unittest.TestCase):
    def setUp(self):
        self.pkg_id, self.filename, self.data = build_package(KIND_SUBMISSION, {"device_code": "T-01"}, PASSPHRASE)

    def assertRejected(self, filename, data, phrase, passphrase=PASSPHRASE, kinds=(KIND_SUBMISSION,)):
        with self.assertRaises(PackageRejected) as context:
            open_package(filename, data, passphrase, expected_kinds=kinds)
        self.assertIn(phrase, context.exception.reason)

    def test_round_trip(self):
        header, payload = open_package(self.filename, self.data, PASSPHRASE)
        self.assertEqual(header["pkg_id"], self.pkg_id)
        self.assertEqual(payload, {"device_code": "T-01"})

    def test_filename_sorts_by_creation_time(self):
        later = build_package(KIND_SUBMISSION, {}, PASSPHRASE)[1]
        self.assertLessEqual(self.filename, later)

    def test_truncated(self):
        self.assertRejected(self.filename, self.data[:-10], "长度")

    def test_bit_flip(self):
        tampered = bytearray(self.data)
        tampered[-5] ^= 0x01
        self.assertRejected(self.filename, bytes(tampered), "校验和")

    def test_tamper_with_recomputed_checksum(self):
        # 篡改者改了密文并重算包头校验和：校验和这关能过，认证解密这关必须拦下
        magic, header_line, body = self.data.split(b"\n", 2)
        body = body[:-6] + (b"AAAAAA" if body[-6:] != b"AAAAAA" else b"BBBBBB")
        header = json.loads(header_line)
        header["body_sha256"] = hashlib.sha256(body).hexdigest()
        forged = magic + b"\n" + json.dumps(header).encode() + b"\n" + body
        self.assertRejected(self.filename, forged, "认证")

    def test_wrong_passphrase(self):
        self.assertRejected(self.filename, self.data, "认证", passphrase="other")

    def test_swapped_body(self):
        other_id, _, other = build_package(KIND_SUBMISSION, {"device_code": "T-02"}, PASSPHRASE)
        magic, header_line, _ = self.data.split(b"\n", 2)
        _, _, other_body = other.split(b"\n", 2)
        header = json.loads(header_line)
        header["body_length"] = len(other_body)
        header["body_sha256"] = hashlib.sha256(other_body).hexdigest()
        forged = magic + b"\n" + json.dumps(header).encode() + b"\n" + other_body
        self.assertRejected(self.filename, forged, "不一致")

    def test_renamed_file(self):
        self.assertRejected(self.filename.replace(self.pkg_id, "0" * 32), self.data, "文件名")

    def test_wrong_direction(self):
        self.assertRejected(self.filename, self.data, "种类", kinds=(KIND_CONFIG,))

    def test_not_a_package(self):
        self.assertRejected("x.pkg", b"hello", "魔数")


if __name__ == "__main__":
    unittest.main()
