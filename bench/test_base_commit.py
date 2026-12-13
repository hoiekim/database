"""Unit tests for bench/base_commit.sh, on a repository of its own."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "base_commit.sh"


class BaseCommitTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "bench@example.com")
        self.git("config", "user.name", "bench")
        self.release = self.commit("the release", hours_ago=72, version="0.1.0")
        self.git("tag", "rust-v0.1.0")
        self.yesterday = self.commit("yesterday's", hours_ago=30)
        self.today = self.commit("today's", hours_ago=1)
        self.git("update-ref", "refs/remotes/origin/main", self.today)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def git(self, *args: str, env: dict[str, str] | None = None) -> str:
        done = subprocess.run(["git", *args], cwd=self.repo, env={**os.environ, **(env or {})}, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def commit(self, message: str, hours_ago: float, version: str | None = None) -> str:
        if version is not None:
            (self.repo / "Cargo.toml").write_text(f'[workspace]\n\n[workspace.package]\nversion = "{version}"\n', encoding="utf-8")
        (self.repo / f"made {hours_ago} hours ago").write_text(message, encoding="utf-8")
        self.git("add", "-A")
        when = (datetime.now(timezone.utc) - timedelta(hours=hours_ago)).isoformat()
        self.git("commit", "-q", "-m", message, env={"GIT_AUTHOR_DATE": when, "GIT_COMMITTER_DATE": when})
        return self.git("rev-parse", "HEAD")

    def pull_request(self, version: str | None = None) -> str:
        """A branch off today's main, checked out as its merge into main."""
        self.git("checkout", "-q", "-b", "change")
        self.commit("the change", hours_ago=0.5, version=version)
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "change")
        merge = self.git("rev-parse", "HEAD")
        self.git("reset", "-q", "--hard", self.today)
        self.git("checkout", "-q", "--detach", merge)
        return merge

    def base(self, event: str, asked: str = "") -> subprocess.CompletedProcess[str]:
        return subprocess.run([str(SCRIPT), event, asked], cwd=self.repo, capture_output=True, text=True)

    def test_a_pull_request_is_measured_against_the_branch_it_is_for(self) -> None:
        self.pull_request()
        done = self.base("pull_request")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.today, "the branch it is for"])

    def test_the_pull_request_of_a_release_is_measured_against_the_release_before_it(self) -> None:
        self.pull_request(version="0.2.0")
        done = self.base("pull_request")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.release, "the release rust-v0.1.0"])

    def test_the_nights_run_measures_what_the_day_merged_and_against_the_last_release_on_a_day_nothing_was(self) -> None:
        # Merged today, made on a branch since yesterday's: never what
        # main was.
        self.git("checkout", "-q", "-b", "change", self.yesterday)
        self.commit("the change", hours_ago=26)
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "change")
        done = self.base("schedule")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.yesterday, "main a day before"])
        self.git("reset", "-q", "--hard", self.yesterday)
        done = self.base("schedule")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.release, "the last release rust-v0.1.0"])
        # A release is the Rust group's tag: each group tags its own, and
        # the image's may be on a commit later than the crates'.
        self.git("tag", "docker-v0.1.0", self.yesterday)
        done = self.base("schedule")
        self.assertEqual(done.stdout.splitlines()[0], self.release)
        self.git("tag", "-d", "docker-v0.1.0")
        # The newest release main holds, not one made on a branch since.
        self.git("tag", "rust-v0.2.0", self.today)
        done = self.base("schedule")
        self.assertEqual(done.stdout.splitlines()[0], self.release)
        self.git("tag", "-d", "rust-v0.2.0")
        # On the release itself, nothing: a build is not measured against itself.
        self.git("tag", "rust-v0.1.1", self.yesterday)
        done = self.base("schedule")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout, "")
        # And before any release, nothing.
        self.git("tag", "-d", "rust-v0.1.1", "rust-v0.1.0")
        done = self.base("schedule")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout, "")

    def test_a_night_on_a_repository_younger_than_a_day_is_measured_against_its_last_release(self) -> None:
        # Every commit of the day: none is a day old on main's first parents.
        self.git("checkout", "-q", "--orphan", "young")
        self.git("rm", "-q", "-rf", ".")
        first = self.commit("the first", hours_ago=3, version="0.3.0")
        self.git("tag", "rust-v0.3.0")
        self.commit("the second", hours_ago=2)
        done = self.base("schedule")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [first, "the last release rust-v0.3.0"])

    def test_one_asked_for_by_name_is_that_one_and_one_that_is_not_a_commit_is_an_error(self) -> None:
        done = self.base("workflow_dispatch", "rust-v0.1.0")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.release, "rust-v0.1.0, as asked"])
        done = self.base("workflow_dispatch", "no-such-commit")
        self.assertNotEqual(done.returncode, 0)
        self.assertEqual(done.stdout, "")

    def test_a_branch_asked_for_by_name_that_is_the_remotes_alone_is_its_tip(self) -> None:
        # As a checkout leaves another branch: under the remote's name.
        self.git("checkout", "-q", "-b", "other", self.yesterday)
        other = self.commit("the other's", hours_ago=2)
        self.git("checkout", "-q", "main")
        self.git("update-ref", "refs/remotes/origin/other", other)
        self.git("branch", "-q", "-D", "other")
        done = self.base("workflow_dispatch", "other")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [other, "other, as asked"])

    def test_one_asked_for_on_another_branch_is_measured_against_where_it_left_main(self) -> None:
        self.git("checkout", "-q", "-b", "change", self.yesterday)
        self.commit("the change", hours_ago=0.5)
        done = self.base("workflow_dispatch")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.splitlines(), [self.yesterday, "where it left main"])


if __name__ == "__main__":
    unittest.main()
