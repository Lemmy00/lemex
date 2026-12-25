import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from check_npm_release_reuse import RUNTIME_PATHS
from plan_npm_release import PLATFORMS, main, partial_plan, raw_outputs_source


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.source = {
            "status": "completed",
            "conclusion": "cancelled",
            "event": "workflow_dispatch",
            "head_branch": "main",
            "path": ".github/workflows/npm-release.yml",
            "head_sha": "a" * 40,
            "repository": {"full_name": "Lemmy00/lemex"},
            "head_repository": {"full_name": "Lemmy00/lemex"},
        }
        self.jobs = [
            {"name": f"build (runner, target, {p['package']})", "conclusion": "success"}
            for p in PLATFORMS
            if p["package"] != "lemex-darwin-x64"
        ]
        self.artifacts = [
            {"name": f"npm-{p['package']}", "expired": False}
            for p in PLATFORMS
            if p["package"] != "lemex-darwin-x64"
        ]

    def plan(self):
        return partial_plan(
            self.source, "Lemmy00/lemex", "main", self.jobs, self.artifacts
        )

    def test_recovery_only_builds_missing_intel_package(self):
        revision, matrix = self.plan()
        self.assertEqual(revision, "a" * 40)
        self.assertEqual([p["package"] for p in matrix], ["lemex-darwin-x64"])

    def test_only_final_package_jobs_validate_retained_artifacts(self):
        for prefix in ("voice", "binaries"):
            self.jobs.append(
                {
                    "name": self.jobs[0]["name"].replace("build", prefix, 1),
                    "conclusion": "failure",
                }
            )
        self.assertEqual(self.plan()[1][0]["package"], "lemex-darwin-x64")

    def test_running_foreign_or_successful_runs_cannot_be_partial_sources(self):
        for update in (
            {"status": "in_progress"},
            {"conclusion": "success"},
            {"head_branch": "other"},
            {"repository": {"full_name": "someone/lemex"}},
        ):
            with self.subTest(update=update):
                original = self.source.copy()
                self.source.update(update)
                with self.assertRaises(ValueError):
                    self.plan()
                self.source = original

    def test_failed_job_expired_or_duplicate_artifact_is_rejected(self):
        self.jobs[0]["conclusion"] = "failure"
        with self.assertRaisesRegex(ValueError, "successful platform job"):
            self.plan()
        self.jobs[0]["conclusion"] = "success"
        self.artifacts[0]["expired"] = True
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.plan()
        self.artifacts[0]["expired"] = False
        self.artifacts.append(self.artifacts[0])
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.plan()


class RawOutputRecoveryTests(unittest.TestCase):
    def setUp(self):
        RecoveryTests.setUp(self)
        self.raw_jobs = [
            {
                "name": f"{kind} (runner, target, {platform['package']})",
                "status": "completed",
                "conclusion": "success",
            }
            for platform in PLATFORMS
            for kind in ("binaries", "voice")
        ]
        self.raw_artifacts = [
            {"name": f"{kind}-{platform['package']}", "expired": False}
            for platform in PLATFORMS
            for kind in ("binaries", "voice")
        ]

    def raw_source(self):
        return raw_outputs_source(
            self.source, "Lemmy00/lemex", "main", self.raw_jobs, self.raw_artifacts
        )

    def test_all_eight_successful_outputs_allow_packaging_only_recovery(self):
        self.assertEqual(self.raw_source(), "a" * 40)

    def test_missing_output_falls_back_to_partial_package_recovery(self):
        self.raw_artifacts.pop()
        self.assertIsNone(self.raw_source())
        _, missing = partial_plan(
            self.source, "Lemmy00/lemex", "main", self.jobs, self.artifacts
        )
        self.assertEqual(missing[0]["package"], "lemex-darwin-x64")

    def test_raw_output_requires_completed_successful_job(self):
        for field, value in (("status", "in_progress"), ("conclusion", "failure")):
            with self.subTest(field=field):
                original = self.raw_jobs[0][field]
                self.raw_jobs[0][field] = value
                with self.assertRaisesRegex(ValueError, "successful build job"):
                    self.raw_source()
                self.raw_jobs[0][field] = original

    def test_ambiguous_job_and_expired_or_duplicate_output_are_rejected(self):
        self.raw_jobs.append(self.raw_jobs[0])
        with self.assertRaisesRegex(ValueError, "successful build job"):
            self.raw_source()
        self.raw_jobs.pop()
        self.raw_artifacts[0]["expired"] = True
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.raw_source()
        self.raw_artifacts[0]["expired"] = False
        self.raw_artifacts.append(self.raw_artifacts[0])
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.raw_source()

    def test_raw_recovery_rejects_running_successful_and_foreign_sources(self):
        for field, value in (
            ("status", "in_progress"),
            ("conclusion", "success"),
            ("head_branch", "other"),
            ("head_repository", {"full_name": "someone/lemex"}),
        ):
            with self.subTest(field=field):
                original = self.source[field]
                self.source[field] = value
                with self.assertRaises(ValueError):
                    self.raw_source()
                self.source[field] = original

    def test_main_checks_native_inputs_and_emits_original_source_and_raw_run(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            env = {
                "RECOVER_RUN_ID": "123", "REUSE_RUN_ID": "",
                "REPOSITORY": "Lemmy00/lemex", "REF_NAME": "main",
                "GITHUB_OUTPUT": str(output),
            }
            with (
                patch.dict(os.environ, env),
                patch("plan_npm_release.api", side_effect=[
                    self.source, {"jobs": self.raw_jobs}, {"artifacts": self.raw_artifacts},
                ]),
                patch("plan_npm_release.subprocess.check_output", return_value="b" * 40),
                patch("plan_npm_release.subprocess.run", return_value=Mock(returncode=0)) as run,
            ):
                main()
            fields = dict(line.split("=", 1) for line in output.read_text().splitlines())
            self.assertEqual(fields["source_commit"], "a" * 40)
            self.assertEqual(fields["raw_run_id"], "123")
            self.assertEqual(json.loads(fields["matrix"])["include"], PLATFORMS)
            run.assert_any_call(
                ["git", "diff", "--exit-code", "a" * 40, "HEAD", "--", *RUNTIME_PATHS],
                check=True,
            )


if __name__ == "__main__":
    unittest.main()
