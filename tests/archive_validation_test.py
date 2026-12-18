"""Unit tests for pre-extraction release archive safeguards."""

import importlib.util
import stat
import struct
import tempfile
import unittest
import zipfile
import zlib
from pathlib import Path
from unittest import mock


MODULE_PATH = Path(__file__).resolve().parents[1] / "scripts" / "validate-release-archive.py"
SPEC = importlib.util.spec_from_file_location("validate_release_archive", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
validator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(validator)


class ArchiveValidationTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="mss-archive-test-")
        self.addCleanup(temporary.cleanup)
        self.tmp_path = Path(temporary.name)

    def test_bounded_snapshot_stops_at_limit_and_removes_partial_file(self):
        source = self.tmp_path / "oversized.bin"
        snapshot = self.tmp_path / "snapshot.bin"
        source.write_bytes(b"x" * 65)

        with self.assertRaisesRegex(ValueError, "exceeds 64-byte limit"):
            validator.bounded_snapshot(source, snapshot, max_bytes=64)

        self.assertFalse(snapshot.exists())

    def test_bounded_snapshot_does_not_delete_an_existing_destination(self):
        source = self.tmp_path / "source.bin"
        snapshot = self.tmp_path / "snapshot.bin"
        source.write_bytes(b"ok")
        snapshot.write_bytes(b"preserve")

        with self.assertRaises(FileExistsError):
            validator.bounded_snapshot(source, snapshot, max_bytes=64)

        self.assertEqual(snapshot.read_bytes(), b"preserve")

    def test_zip_member_limit_is_checked_before_zipfile_materializes_members(self):
        archive_path = self.tmp_path / "many-members.zip"
        with zipfile.ZipFile(archive_path, "w") as archive:
            archive.writestr("one", "1")
            archive.writestr("two", "2")

        with mock.patch.object(validator, "MAX_MEMBERS", 1):
            with self.assertRaisesRegex(ValueError, "more than 1 members"):
                validator.validate_zip_directory_size(archive_path)

    def test_zip_symlink_metadata_is_rejected(self):
        archive_path = self.tmp_path / "symlink.zip"
        with zipfile.ZipFile(archive_path, "w") as archive:
            link = zipfile.ZipInfo("link")
            link.create_system = 3
            link.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(link, "target")

        with self.assertRaisesRegex(ValueError, "links and special files are forbidden"):
            validator.validate_zip(archive_path)

    def test_zip_unicode_path_extra_field_is_checked_before_extraction(self):
        archive_path = self.tmp_path / "unicode-traversal.zip"
        stored_name = b"safe.txt"
        unicode_name = b"../outside"
        extra = struct.pack(
            "<HHBI",
            0x7075,  # Info-ZIP Unicode Path extra field
            1 + 4 + len(unicode_name),
            1,
            zlib.crc32(stored_name),
        ) + unicode_name
        member = zipfile.ZipInfo(stored_name.decode("ascii"))
        member.extra = extra
        with zipfile.ZipFile(archive_path, "w") as archive:
            archive.writestr(member, b"payload")

        # Both Python's ZIP reader and the system unzip honor this alternate name;
        # validating only the raw central-directory filename would miss traversal.
        with zipfile.ZipFile(archive_path) as archive:
            self.assertEqual(archive.infolist()[0].filename, "../outside")
        with self.assertRaisesRegex(ValueError, "unsafe archive member path"):
            validator.validate_zip(archive_path)


if __name__ == "__main__":
    unittest.main()
