"""Offline publication checks. All external commands, including signing, are mocked."""

import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import release


REPO = "keytrap-x86/betterdrive"
VERSION = "1.2.3"
TAG = "v" + VERSION
SHA = "a" * 40


def populate(folder):
    for name, suffix in release.ARTIFACTS.items():
        artifact = folder / name
        artifact.mkdir()
        (artifact / f"BetterDrive-{VERSION}-{suffix}").write_text(suffix)


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        populate(self.directory)
        self.remote = release.names(release.assets(self.directory, VERSION))
        self.draft = True
        self.job = "success"
        self.immutable = True
        self.swap_at_publish = False
        self.signatures = 0
        self.uploads = 0
        self.skip_signature = self.swap_upload = False
        for override in [
            patch.dict(os.environ, {"CONFIRM_UPDATE_COMMIT": SHA, "PUBLISH": "1"}, clear=True),
            patch.object(release, "output", self.output),
            patch.object(release, "api", self.api),
            patch.object(release.subprocess, "run", self.run_command),
        ]:
            override.start()
            self.addCleanup(override.stop)

    def output(self, *args):
        if args[:2] == ("gh", "api"):
            return "89"
        if args[:2] == ("git", "rev-parse"):
            return SHA
        if args[:2] == ("cargo", "metadata"):
            return json.dumps({"packages": [{"name": "bd-app", "version": VERSION}]})
        self.assertEqual(args, ("git", "status", "--porcelain"))
        return ""

    def api(self, repo, path, *args):
        self.assertEqual(repo, REPO)
        if path == "immutable-releases":
            return {"enabled": self.immutable}
        if path == f"commits/refs/tags/{TAG}":
            return {"sha": SHA}
        if path == "branches/main":
            return {"commit": {"sha": SHA}}
        if path == f"compare/{SHA}...{SHA}":
            return {"merge_base_commit": {"sha": SHA}}
        if path.startswith("actions/workflows/ci.yml/runs?"):
            return {"workflow_runs": [{"id": 123, "head_sha": SHA, "head_branch": TAG,
                                       "conclusion": "success", "event": "push"}]}
        if path == "actions/runs/123/jobs?per_page=100":
            return {"jobs": [{"name": "release", "conclusion": self.job}]}
        self.assertEqual(path, "releases/89")
        if args:
            self.assertIn("PATCH", args)
            self.assertIn("latest.json.sig", self.remote)
            self.draft = False
            if self.swap_at_publish:
                self.remote["latest.json"] = "changed"
        return {"draft": self.draft, "immutable": self.immutable and not self.draft,
                "prerelease": False, "tag_name": TAG, "assets": [
            {"name": name, "digest": sha, "state": "uploaded"} for name, sha in self.remote.items()
        ]}

    def run_command(self, command, **options):
        self.assertTrue(options["check"])
        if command[:3] == ["gh", "run", "download"]:
            self.assertEqual(command[3], "123")
            populate(command[command.index("--dir") + 1])
        elif command[0] == release.ROOT / "mac/sign-update.sh":
            self.signatures += 1
            manifest = command[1]
            self.assertTrue(manifest.is_absolute())
            body = json.loads(manifest.read_bytes())
            self.assertEqual(body["version"], VERSION)
            self.assertEqual(body["page"], f"https://github.com/{REPO}/releases/tag/{TAG}")
            self.assertEqual({a["name"]: a["digest"] for a in body["assets"]}, self.remote)
            for asset in body["assets"]:
                self.assertEqual(asset["url"], f"https://github.com/{REPO}/releases/download/{TAG}/{asset['name']}")
            if not self.skip_signature:
                manifest.with_suffix(".json.sig").write_bytes(b"mock signature")
        elif command[:2] == ["cargo", "run"]:
            self.assertIn("verify-update", command)
            self.assertEqual(len(command[command.index("--") + 1:]), 6)
            self.assertEqual(self.signatures, 1)
        else:
            self.assertEqual(command[:6], ["gh", "release", "upload", TAG, "--repo", REPO])
            self.uploads += 1
            for file in command[6:]:
                self.assertNotIn(file.name, self.remote)
                self.remote[file.name] = "changed" if self.swap_upload else release.digest(file)

    def publish(self):
        files = [self.directory / f"BetterDrive-{VERSION}-macos-universal.dmg", self.directory / "appcast.xml"]
        for file in files:
            file.write_text("mock")
        release.main("publish", REPO, VERSION, *files)

    def test_signed_publish(self):
        self.publish()
        self.assertFalse(self.draft)
        self.assertEqual((self.signatures, self.uploads, len(self.remote)), (1, 1, 8))

    def test_ci_resumes_matching_draft_without_a_manifest(self):
        self.remote.popitem()
        release.prepare(REPO, TAG, SHA, self.directory)
        self.assertTrue(self.draft)
        self.assertEqual((self.signatures, self.uploads, len(self.remote)), (0, 1, 4))

    def test_creation_only_prepares_a_draft(self):
        self.remote.clear()
        with patch.object(release, "release_id", side_effect=["", "89"]), \
                patch.object(release, "output", return_value="Release notes"), \
                patch.object(release.subprocess, "run") as run:
            run.side_effect = lambda cmd, **opts: (
                None if cmd[2] == "create" else self.run_command(cmd, **opts))
            release.prepare(REPO, TAG, SHA, self.directory)
            create = run.call_args_list[0].args[0]
            self.assertIn("--draft", create)
            self.assertIn("--verify-tag", create)
            self.assertIn(SHA, create)
        self.assertEqual((self.signatures, self.uploads, len(self.remote)), (0, 1, 4))

    def test_already_published(self):
        self.draft = False
        with self.assertRaises(SystemExit):
            release.prepare(REPO, TAG, SHA, self.directory)
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertEqual((self.signatures, self.uploads), (0, 0))

    def test_refuse_extra_file_or_changed_asset(self):
        (self.directory / "latest.json").touch()
        with self.assertRaises(SystemExit):
            release.prepare(REPO, TAG, SHA, self.directory)
        self.remote[next(iter(self.remote))] = "changed"
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertEqual((self.signatures, self.uploads), (0, 0))

    def test_no_signing_without_successful_tag_job_and_confirmed_sha(self):
        self.job = "skipped"
        with self.assertRaises(SystemExit):
            self.publish()
        self.job = "success"
        os.environ["CONFIRM_UPDATE_COMMIT"] = "b" * 40
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertEqual((self.signatures, self.uploads), (0, 0))

    def test_missing_signature_stops_upload(self):
        self.skip_signature = True
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertEqual(self.uploads, 0)

    def test_requires_immutability_before_signing(self):
        self.immutable = False
        with self.assertRaisesRegex(SystemExit, "enable release immutability"):
            self.publish()
        self.assertEqual((self.signatures, self.uploads), (0, 0))

    def test_concurrent_change_on_publication_raises_an_alert(self):
        self.swap_at_publish = True
        with self.assertRaisesRegex(SystemExit, "may be public"):
            self.publish()

    def test_changed_upload_stays_draft(self):
        self.swap_upload = True
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertTrue(self.draft)


if __name__ == "__main__":
    unittest.main()
