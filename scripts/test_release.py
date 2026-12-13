import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from release import (plan, publish_image_tag, release_type, render_changelog, reserve, resolve_image_digest,
                     semver, stamp, update_store, verify_image, verify_latest)


class ReleasePlanTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.repo = Path(self.directory.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "ci@example.invalid")
        self.git("config", "user.name", "CI test")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "core.hooksPath", "/dev/null")
        self.commit("initial")

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.repo), *args], text=True).strip()

    def commit(self, message):
        self.git("commit", "--allow-empty", "-qm", message)
        return self.git("rev-parse", "HEAD")

    def local_remote(self):
        remote = self.repo / "origin.git"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(remote)], check=True)
        self.git("remote", "add", "origin", str(remote))
        self.git("push", "-q", "--tags", "origin", "main")
        return remote

    def test_initial_default_patch(self):
        self.assertEqual(plan(self.repo)["version"], "0.0.1")
        self.assertEqual(self.git("tag"), "")  # planning never creates tags

    def test_numeric_order_and_legacy_prefix(self):
        self.git("tag", "0.2.9")
        self.commit("fix: previous")
        self.git("tag", "v0.2.10")
        self.git("tag", "20.0.0-rc.1")  # not a stable release
        self.commit("fix: current")
        self.assertEqual(plan(self.repo)["version"], "0.2.11")

    def test_annotated_tags_and_minor_bump(self):
        self.git("tag", "-a", "0.2.3", "-m", "Release")
        self.commit("feat(ui): help")
        self.commit("fix: navigation")
        self.assertEqual(plan(self.repo)["version"], "0.3.0")

    def test_breaking_change_resets_minor_and_patch(self):
        self.git("tag", "0.2.3")
        self.commit("feat!: changed protocol")
        self.assertEqual(plan(self.repo)["version"], "1.0.0")

    def test_retry_after_tag_reuses_exact_version(self):
        self.git("tag", "0.2.3")
        self.commit("fix: camera")
        before = plan(self.repo)
        self.git("tag", before["tag"])
        after = plan(self.repo)
        self.assertEqual(after["version"], before["version"])
        self.assertEqual(after["sha"], before["sha"])
        self.assertTrue(after["reused"])
        self.assertEqual(after["bump"], "none")
        self.commit("fix: next")
        self.assertEqual(plan(self.repo)["version"], "0.2.5")

    def test_retry_old_commit_cannot_downgrade(self):
        old = self.git("rev-parse", "HEAD")
        self.git("tag", "0.2.3")
        self.commit("fix: next")
        self.git("tag", "0.2.4")
        self.git("checkout", "-q", "--detach", old)
        with self.assertRaisesRegex(ValueError, "refusing a rollback"):
            plan(self.repo)

    def test_failed_run_before_tag_is_deterministic(self):
        self.git("tag", "0.2.3")
        self.commit("chore: build")
        self.assertEqual(plan(self.repo), plan(self.repo))
        self.assertEqual(plan(self.repo)["version"], "0.2.4")

    def test_partial_release_is_reused_on_same_sha_and_skipped_on_a_new_sha(self):
        self.git("tag", "0.2.3")
        sha = self.commit("fix: camera")
        remote = self.local_remote()
        initial = plan(self.repo)
        reserve(self.repo, initial["version"], sha)
        self.assertEqual(self.git("tag"), "0.2.3")

        # A fresh runner can resume after upload or failed smoke testing.
        retry = self.repo / "retry"
        subprocess.run(["git", "clone", "-q", str(remote), str(retry)], check=True)
        saved = plan(retry)
        self.assertEqual(saved["version"], "0.2.4")
        self.assertTrue(saved["reused"])
        reserve(retry, saved["version"], sha)

        self.git("fetch", "-q", "origin", "--tags")
        new_sha = self.commit("fix: next")
        self.assertEqual(plan(self.repo)["version"], "0.2.5")
        reserve(self.repo, "0.2.5", new_sha)
        self.git("tag", "0.2.5")
        self.git("fetch", "-q", "origin", "--tags")
        # A run resumed after writing the source tag can repair the store.
        self.assertTrue(plan(self.repo)["reused"])
        self.assertEqual(plan(self.repo)["version"], "0.2.5")
        with self.assertRaisesRegex(ValueError, "checkout no longer matches"):
            reserve(self.repo, "0.2.5", sha)

    def test_reservation_rejects_a_stale_plan_without_replacing_its_owner(self):
        initial_sha = self.git("rev-parse", "HEAD")
        self.local_remote()
        reserve(self.repo, "0.0.1", initial_sha)
        next_sha = self.commit("fix: next")
        self.assertEqual(plan(self.repo)["version"], "0.0.1")
        with self.assertRaisesRegex(ValueError, "reserved by another commit"):
            reserve(self.repo, "0.0.1", next_sha)
        ref = "refs/tags/release-reservations/0.0.1"
        self.assertEqual(self.git("ls-remote", "--refs", "origin", ref), f"{initial_sha}\t{ref}")
        self.git("fetch", "-q", "origin", "--tags")
        self.assertEqual(plan(self.repo)["version"], "0.0.2")

    def test_reserved_high_water_preserves_conventional_bump_from_public_tag(self):
        self.git("tag", "0.2.3")
        self.commit("feat: browser")
        self.git("tag", "release-reservations/0.3.0")
        self.commit("fix: next")
        self.assertEqual(plan(self.repo)["version"], "0.3.1")
        self.assertEqual(plan(self.repo)["bump"], "minor")
        self.commit("feat!: changed protocol")
        self.assertEqual(plan(self.repo)["version"], "1.0.0")

    def test_shallow_clone_is_rejected(self):
        destination = self.repo / "clone"
        subprocess.run(["git", "clone", "-q", "--depth=1", self.repo.as_uri(), str(destination)], check=True)
        with self.assertRaisesRegex(ValueError, "full history"):
            plan(destination)


class VersionRulesTest(unittest.TestCase):
    def test_conventional_commit_rules(self):
        cases = [
            (["docs: typo"], "patch"), (["fix(api): bug"], "patch"),
            (["feat(ui): screen", "fix: bug"], "minor"),
            (["refactor!: API"], "major"), (["feat(api)!: API"], "major"),
            (["feat: API\n\nBREAKING CHANGE: changed shape"], "major"),
            (["fix: API\n\nBREAKING-CHANGE: removed field"], "major"),
            (["docs: explain feat! without changing an API"], "patch"),
        ]
        for messages, expected in cases:
            with self.subTest(messages=messages):
                self.assertEqual(release_type(messages), expected)

    def test_version_input_rejects_prereleases_and_shell_metacharacters(self):
        for value in ["v1.2.3", "1.2.3-rc.1", "01.2.3", "1.2", "1.2.3\n", "$(id)", "1.2.3;exit"]:
            with self.subTest(value=value), self.assertRaises(ValueError):
                semver(value)


class ChangelogTest(unittest.TestCase):
    def test_numeric_order_future_filter_and_preserved_store_history(self):
        source = "# Notes\n\n## 0.2.10\n\n- Current.\n\n## 0.2.11\n\n- Future.\n"
        old = "# Notes\n\n## 0.2.9\n\n- Published.\n\n## 0.1.0\n\n- First.\n"
        rendered = render_changelog(source, "0.2.10", old)
        self.assertNotIn("Future", rendered)
        self.assertIn("- Published.", rendered)
        self.assertIn("- First.", rendered)
        self.assertLess(rendered.index("## 0.2.10"), rendered.index("## 0.2.9"))
        self.assertEqual(render_changelog(source, "0.2.10", rendered), rendered)

    def test_missing_empty_duplicate_and_invalid_versions_fail(self):
        for source in [
            "# Notes\n", "## 0.2.3\n- Old\n", "## 0.3.0\n### Added\n",
            "## 0.3.0\n- One\n## 0.3.0\n- Two\n", "## Unreleased\n- Pending\n",
        ]:
            with self.subTest(source=source), self.assertRaises(ValueError):
                render_changelog(source, "0.3.0")

    def test_newer_or_malformed_store_history_is_not_discarded(self):
        source = "## 0.3.0\n- Current\n"
        for old in ["## 0.4.0\n- Newer\n", "## Unknown\n- Manual notes\n"]:
            with self.subTest(old=old), self.assertRaises(ValueError):
                render_changelog(source, "0.3.0", old)


class ReleaseFilesTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.repo = Path(self.directory.name)

    def test_stamp_updates_root_manifest_and_lock_without_touching_dependencies(self):
        root = Path(__file__).resolve().parents[1]
        for filename in ["Cargo.toml", "Cargo.lock"]:
            (self.repo / filename).write_bytes((root / filename).read_bytes())
        before = tomllib.loads((self.repo / "Cargo.lock").read_text())
        stamp(self.repo, "0.3.0")
        after = tomllib.loads((self.repo / "Cargo.lock").read_text())
        self.assertEqual(tomllib.loads((self.repo / "Cargo.toml").read_text())["package"]["version"], "0.3.0")
        for old, new in zip(before["package"], after["package"], strict=True):
            if old["name"] == "telegram_ha_bot":
                self.assertEqual(new["version"], "0.3.0")
            else:
                self.assertEqual(old, new)
        stamp(self.repo, "0.3.0")  # repeat is safe
        self.assertEqual(tomllib.loads((self.repo / "Cargo.lock").read_text()), after)

    def store(self, contents='version: "0.2.3"\nimage: "ghcr.io/anykei/telegram_ha_bot"\noptions:\n  token: ""\n'):
        path = self.repo / "config.yaml"
        path.write_text(contents)
        return path

    def test_store_preserves_other_properties_and_is_retry_safe(self):
        path = self.store()
        self.assertTrue(update_store(path, "0.3.0", "ghcr.io/anykei/telegram_ha_bot"))
        updated = path.read_text()
        self.assertIn('version: "0.3.0"', updated)
        self.assertTrue(updated.endswith('options:\n  token: ""\n'))
        self.assertFalse(update_store(path, "0.3.0", "ghcr.io/anykei/telegram_ha_bot"))
        self.assertEqual(path.read_text(), updated)

    def test_latest_preflight_requires_store_version_to_match(self):
        path = self.store()
        image = "ghcr.io/anykei/telegram_ha_bot"
        with self.assertRaisesRegex(ValueError, "already publish"):
            update_store(path, "0.3.0", image, check=True, require_current=True)
        with self.assertRaisesRegex(ValueError, "downgrade"):
            update_store(path, "0.2.2", image, check=True, require_current=True)
        self.assertFalse(update_store(path, "0.2.3", image, check=True, require_current=True))

    def test_latest_preflight_rejects_same_version_metadata_drift(self):
        path = self.store('slug: bot\nversion: "0.3.0"\nimage: expected\noptions:\n  enabled: true\n')
        source = self.repo / "source.yaml"
        source.write_text(path.read_text().replace('"0.3.0"', '"0.1.0"'))
        notes = self.repo / "notes.md"
        notes.write_text("## 0.3.0\n- Release notes\n")
        published_notes = path.with_name("CHANGELOG.md")
        args = (path, "0.3.0", "expected", notes)
        self.assertTrue(update_store(*args, config_source=source))
        self.assertFalse(update_store(*args, check=True, config_source=source, require_current=True))

        for file in [path, published_notes]:
            with self.subTest(file=file.name):
                original = file.read_bytes()
                file.write_bytes(original + b"\n")
                before = (path.read_bytes(), published_notes.read_bytes())
                self.assertTrue(update_store(*args, check=True, config_source=source))
                with self.assertRaisesRegex(ValueError, "configuration or changelog differs"):
                    update_store(*args, check=True, config_source=source, require_current=True)
                self.assertEqual((path.read_bytes(), published_notes.read_bytes()), before)
                file.write_bytes(original)

    def test_bad_store_config_is_not_changed(self):
        cases = [
            ('version: "0.2.3"\nversion: "0.2.4"\nimage: expected\n', "0.3.0", "expected"),
            ('name: test\nimage: expected\n', "0.3.0", "expected"),
            ('version: "0.4.0"\nimage: expected\n', "0.3.0", "expected"),
            ('version: "0.2.3"\nimage: wrong\n', "0.3.0", "expected"),
        ]
        for text, version, image in cases:
            path = self.store(text)
            with self.subTest(text=text), self.assertRaises(ValueError):
                update_store(path, version, image)
            self.assertEqual(path.read_text(), text)

    def test_store_notes_preflight_publish_retry_and_repair(self):
        path = self.store()
        original = path.read_bytes()
        source = self.repo / "CHANGELOG.ha.md"
        source.write_text("# Notes\n\n## 0.3.0\n\n- Новый интерфейс.\n", encoding="utf-8")
        destination = path.with_name("CHANGELOG.md")
        args = (path, "0.3.0", "ghcr.io/anykei/telegram_ha_bot", source)
        self.assertTrue(update_store(*args, check=True))
        self.assertEqual(path.read_bytes(), original)
        self.assertFalse(destination.exists())
        self.assertTrue(update_store(*args))
        published = (path.read_bytes(), destination.read_bytes())
        self.assertFalse(update_store(*args))
        self.assertEqual((path.read_bytes(), destination.read_bytes()), published)
        self.assertIn("Новый интерфейс", destination.read_text(encoding="utf-8"))
        # Repair a previous config-only store commit on retry, without another bump.
        destination.unlink()
        self.assertTrue(update_store(*args))
        self.assertEqual((path.read_bytes(), destination.read_bytes()), published)

    def test_invalid_notes_never_advance_store_version(self):
        path = self.store()
        before = path.read_bytes()
        source = self.repo / "CHANGELOG.ha.md"
        destination = path.with_name("CHANGELOG.md")
        destination.write_text("## 0.2.3\n\n- Existing notes.\n")
        previous = destination.read_bytes()
        args = (path, "0.3.0", "ghcr.io/anykei/telegram_ha_bot", source)
        with self.assertRaises(OSError):
            update_store(*args)
        source.write_text("## 0.2.3\n\n- Old notes only.\n")
        with self.assertRaisesRegex(ValueError, "Missing changelog"):
            update_store(*args)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(destination.read_bytes(), previous)

    def test_invalid_store_never_overwrites_changelog(self):
        path = self.store('version: "0.4.0"\nimage: "expected"\n')
        source = self.repo / "CHANGELOG.ha.md"
        source.write_text("## 0.3.0\n- Incoming\n")
        destination = path.with_name("CHANGELOG.md")
        destination.write_text("## 0.4.0\n- Published\n")
        before = (path.read_bytes(), destination.read_bytes())
        with self.assertRaisesRegex(ValueError, "downgrade"):
            update_store(path, "0.3.0", "expected", source)
        self.assertEqual((path.read_bytes(), destination.read_bytes()), before)

    def test_source_config_is_authoritative_but_release_version_is_computed(self):
        path = self.store('slug: bot\nversion: "0.2.3"\nimage: expected\noptions:\n  old: true\n')
        source = self.repo / "source.yaml"
        source.write_text('name: "Бот"\nslug: bot\nversion: "0.1.0"\nimage: expected\n'
                          'options:\n  extra_options: ""\nschema:\n  extra_options: str\n', encoding="utf-8")
        original = path.read_bytes()
        incoming = source.read_bytes()
        args = (path, "0.4.0", "expected")
        self.assertTrue(update_store(*args, config_source=source, check=True))
        self.assertEqual(path.read_bytes(), original)
        self.assertTrue(update_store(*args, config_source=source))
        self.assertEqual(path.read_text(encoding="utf-8"),
                         source.read_text(encoding="utf-8").replace('"0.1.0"', '"0.4.0"'))
        self.assertNotIn("old:", path.read_text())
        self.assertEqual(source.read_bytes(), incoming)
        self.assertFalse(update_store(*args, config_source=source))
        # Repair config drift even if the version already matches.
        path.write_text(path.read_text().replace("extra_options: str", "extra_options: bool"))
        self.assertTrue(update_store(*args, config_source=source))
        self.assertIn("extra_options: str", path.read_text())

    def test_source_identity_or_missing_version_cannot_change_store_files(self):
        path = self.store('slug: bot\nversion: "0.2.3"\nimage: expected\n')
        source = self.repo / "source.yaml"
        notes = self.repo / "notes.md"
        notes.write_text("## 0.3.0\n- New\n")
        destination = path.with_name("CHANGELOG.md")
        destination.write_text("## 0.2.3\n- Old\n")
        before = (path.read_bytes(), destination.read_bytes())
        for contents in [
            'slug: other\nversion: "0.1.0"\nimage: expected\n',
            'slug: bot\nversion: "0.1.0"\nimage: other\n',
            'slug: bot\nimage: expected\n',
            'slug: bot\nversion: "0.1.0"\nversion: "0.2.0"\nimage: expected\n',
        ]:
            source.write_text(contents)
            with self.subTest(contents=contents), self.assertRaises(ValueError):
                update_store(path, "0.3.0", "expected", notes, config_source=source)
            self.assertEqual((path.read_bytes(), destination.read_bytes()), before)

    def test_cli_publishes_checked_in_addon_files_and_retries_without_source_changes(self):
        root = Path(__file__).resolve().parents[1]
        source = root / "ha-addon/config.yaml"
        notes = root / "ha-addon/CHANGELOG.md"
        path = self.store(source.read_text(encoding="utf-8"))
        originals = (source.read_bytes(), notes.read_bytes(), path.read_bytes())
        command = [sys.executable, str(root / "scripts/release.py"), "store", "--path", str(path),
                   "--version", "0.4.0", "--image", "ghcr.io/anykei/telegram_ha_bot",
                   "--config-source", str(source), "--changelog", str(notes)]
        subprocess.run(command + ["--check"], check=True, capture_output=True)
        self.assertEqual(path.read_bytes(), originals[2])
        self.assertFalse(path.with_name("CHANGELOG.md").exists())
        subprocess.run(command, check=True, capture_output=True)
        published = (path.read_bytes(), path.with_name("CHANGELOG.md").read_bytes())
        subprocess.run(command, check=True, capture_output=True)
        self.assertEqual((path.read_bytes(), path.with_name("CHANGELOG.md").read_bytes()), published)
        self.assertIn('version: "0.4.0"', path.read_text())
        self.assertIn("## 0.4.0", path.with_name("CHANGELOG.md").read_text())
        self.assertEqual((source.read_bytes(), notes.read_bytes()), originals[:2])

class RegistryImageTest(unittest.TestCase):
    image = "ghcr.io/anykei/telegram_ha_bot"
    version = "0.3.0"
    sha = "a" * 40
    amd64 = f"sha256:{'b' * 64}"
    arm64 = f"sha256:{'c' * 64}"

    def setUp(self):
        self.manifest = {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "annotations": {
                "org.opencontainers.image.version": self.version,
                "org.opencontainers.image.revision": self.sha,
            },
            "manifests": [
                {"platform": {"os": "linux", "architecture": "arm64", "variant": "v8"},
                 "digest": self.arm64, "mediaType": "application/vnd.oci.image.manifest.v1+json"},
                {"platform": {"os": "linux", "architecture": "amd64"},
                 "digest": self.amd64, "mediaType": "application/vnd.docker.distribution.manifest.v2+json"},
            ],
        }

    def test_registry_image_requires_matching_source_version_and_both_architectures(self):
        self.manifest["manifests"].extend([
            {"platform": {"os": "unknown", "architecture": "unknown"}},
            {"platform": {"os": "linux", "architecture": "amd64"},
             "annotations": {"vnd.docker.reference.type": "attestation-manifest"}},
        ])
        digests = verify_image(self.manifest, self.version, self.sha)
        self.assertEqual(list(digests.items()), [("linux/amd64", self.amd64), ("linux/arm64", self.arm64)])
        for version, sha in [("0.4.0", self.sha), (self.version, "b" * 40)]:
            with self.subTest(version=version, sha=sha), self.assertRaises(ValueError):
                verify_image(self.manifest, version, sha)

    def test_registry_image_rejects_missing_ambiguous_or_invalid_runtime_manifests(self):
        arm, amd = self.manifest["manifests"]
        cases = {
            "missing": [amd],
            "duplicate": [arm, amd, {**amd, "digest": f"sha256:{'d' * 64}"}],
            "same digest": [arm, {**amd, "digest": self.arm64}],
            "malformed digest": [{**arm, "digest": "latest"}, amd],
            "non-string digest": [{**arm, "digest": 42}, amd],
            "nested index": [{**arm, "mediaType": "application/vnd.oci.image.index.v1+json"}, amd],
        }
        for case, manifests in cases.items():
            with self.subTest(case=case), self.assertRaises(ValueError):
                verify_image({**self.manifest, "manifests": manifests}, self.version, self.sha)

    def test_cli_smokes_exact_child_references_and_reports_runtime_errors(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            index = directory / "index.json"
            calls = directory / "calls"
            docker = directory / "docker"
            docker.write_text(
                '#!/bin/sh\n'
                'printf "%s\\n" "$*" >> "$DOCKER_CALLS"\n'
                'if [ "$6" = "linux/arm64" ]; then\n'
                '  if [ -n "$ARM_ERROR" ]; then\n'
                '    printf "%s\\n" "$ARM_ERROR" >&2\n'
                '    exit 125\n'
                '  fi\n'
                '  printf "%s\\n" "$ARM_VERSION"\n'
                'else\n'
                '  printf "%s\\n" "telegram_ha_bot 0.3.0"\n'
                'fi\n'
            )
            docker.chmod(0o700)
            env = dict(os.environ, PATH=f"{directory}{os.pathsep}{os.environ['PATH']}",
                       DOCKER_CALLS=str(calls), ARM_ERROR="", ARM_VERSION="telegram_ha_bot 0.3.0")
            command = [sys.executable, str(Path(__file__).with_name("release.py")), "verify-image",
                       "--path", str(index), "--version", self.version, "--sha", self.sha]
            index.write_text(json.dumps(self.manifest))

            subprocess.run(command, env=env, capture_output=True, check=True)
            self.assertFalse(calls.exists())
            smoke = [*command, "--runtime-image", self.image]
            subprocess.run(smoke, env=env, capture_output=True, check=True)
            self.assertEqual(calls.read_text().splitlines(), [
                f"run --rm --network none --platform linux/amd64 {self.image}@{self.amd64} --version",
                f"run --rm --network none --platform linux/arm64 {self.image}@{self.arm64} --version",
            ])

            for overrides, error in [({"ARM_ERROR": "exec format error"}, "exec format error"),
                                     ({"ARM_VERSION": "telegram_ha_bot 0.3.1"}, "0.3.1")]:
                with self.subTest(error=error):
                    result = subprocess.run(smoke, env={**env, **overrides}, capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("linux/arm64", result.stderr)
                    self.assertIn(self.arm64, result.stderr)
                    self.assertIn(error, result.stderr)

            calls.unlink()
            self.manifest["manifests"].pop()
            index.write_text(json.dumps(self.manifest))
            result = subprocess.run(smoke, env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("linux/amd64", result.stderr)
            self.assertFalse(calls.exists())


class RegistryResolutionTest(unittest.TestCase):
    image = "ghcr.io/anykei/telegram_ha_bot"
    digest = f"sha256:{'a' * 64}"

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        docker = Path(directory.name) / "docker"
        docker.write_text(
            '#!/bin/sh\n'
            '[ "$*" = "buildx imagetools inspect $EXPECTED_REF --format {{.Manifest.Digest}}" ] || exit 99\n'
            'printf "%s\\n" "$FAKE_OUTPUT"\n'
            'printf "%s\\n" "$FAKE_ERROR" >&2\n'
            'exit "$FAKE_STATUS"\n'
        )
        docker.chmod(0o700)
        environment = patch.dict(os.environ, {
            "PATH": f"{directory.name}{os.pathsep}{os.environ['PATH']}",
            "EXPECTED_REF": f"{self.image}:0.3.0",
            "FAKE_OUTPUT": self.digest,
            "FAKE_ERROR": "",
            "FAKE_STATUS": "0",
        })
        environment.start()
        self.addCleanup(environment.stop)

    def test_exact_manifest_absence_only(self):
        self.assertEqual(resolve_image_digest(self.image, "0.3.0"), self.digest)
        with patch.dict(os.environ, {"FAKE_STATUS": "1", "FAKE_ERROR": f"ERROR: {self.image}:0.3.0: not found"}):
            self.assertIsNone(resolve_image_digest(self.image, "0.3.0", allow_missing=True))
            with self.assertRaises(ValueError):
                resolve_image_digest(self.image, "0.3.0")
        for error in [
            "ERROR: pull access denied, repository not found",
            "ERROR: content at https://proxy.invalid/v2/manifest not found: not found",
            f"ERROR: {self.image}:0.3.1: not found",
            "ERROR: unexpected status: 401 Unauthorized",
            "ERROR: timeout",
        ]:
            with self.subTest(error=error), patch.dict(os.environ, {"FAKE_STATUS": "1", "FAKE_ERROR": error}):
                with self.assertRaises(ValueError):
                    resolve_image_digest(self.image, "0.3.0", allow_missing=True)

    def test_cli_verifies_tag_still_points_to_the_smoke_tested_digest(self):
        script = Path(__file__).with_name("release.py")
        command = [sys.executable, str(script), "resolve-image", "--image", self.image, "--tag", "0.3.0", "--expect"]
        subprocess.run([*command, self.digest], capture_output=True, check=True)
        failed = subprocess.run([*command, f"sha256:{'b' * 64}"], capture_output=True, text=True)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("moved away from the verified digest", failed.stderr)

    def test_latest_guard_checks_same_or_newer_version_of_a_different_digest(self):
        key = "org.opencontainers.image.version"
        verify_latest({"annotations": {key: "0.2.9"}}, "0.3.0")
        for current in ["0.3.0", "0.3.1", "1.0.0", ""]:
            with self.subTest(current=current), self.assertRaises(ValueError):
                verify_latest({"annotations": {key: current}}, "0.3.0")

    def test_version_is_created_from_verified_digest_once_and_foreign_digest_is_preserved(self):
        foreign = f"sha256:{'b' * 64}"
        with patch("release.resolve_image_digest", side_effect=[None, self.digest, self.digest, foreign]), \
             patch("release.subprocess.run") as docker:
            publish_image_tag(self.image, "0.3.0", self.digest)
            publish_image_tag(self.image, "0.3.0", self.digest)
            with self.assertRaisesRegex(ValueError, "different digest"):
                publish_image_tag(self.image, "0.3.0", self.digest)
            docker.assert_called_once_with([
                "docker", "buildx", "imagetools", "create", "--tag",
                f"{self.image}:0.3.0", f"{self.image}@{self.digest}",
            ], check=True)

    def test_latest_advances_from_older_digest_and_refuses_a_moved_source_or_rollback(self):
        previous = f"sha256:{'b' * 64}"
        for current, higher in [("0.2.9", False), ("0.3.1", True)]:
            with self.subTest(current=current), \
                 patch("release.resolve_image_digest", side_effect=[self.digest, previous, self.digest]), \
                 patch("release.subprocess.check_output", return_value=(
                     f'{{"annotations": {{"org.opencontainers.image.version": "{current}"}}}}'
                 )), patch("release.subprocess.run") as docker:
                if higher:
                    with self.assertRaisesRegex(ValueError, "already publishes"):
                        publish_image_tag(self.image, "0.3.0", self.digest, latest=True)
                    docker.assert_not_called()
                else:
                    publish_image_tag(self.image, "0.3.0", self.digest, latest=True)
                    docker.assert_called_once_with([
                        "docker", "buildx", "imagetools", "create", "--tag",
                        f"{self.image}:latest", f"{self.image}@{self.digest}",
                    ], check=True)
        with patch("release.resolve_image_digest", side_effect=[previous, self.digest, self.digest]), \
             patch("release.subprocess.run") as docker:
            with self.assertRaisesRegex(ValueError, "moved away"):
                publish_image_tag(self.image, "0.3.0", self.digest, latest=True)
            publish_image_tag(self.image, "0.3.0", self.digest, latest=True)
            docker.assert_not_called()


if __name__ == "__main__":
    unittest.main()
