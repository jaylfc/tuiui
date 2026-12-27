#!/usr/bin/env python3
"""Tests for scripts/check_doc_gate.py, standard library only (unittest)."""

import io
import importlib.util
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, patch

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

_SPEC = importlib.util.spec_from_file_location(
    "check_doc_gate",
    REPO_ROOT / "scripts" / "check_doc_gate.py",
)
_MOD = importlib.util.module_from_spec(_SPEC)
assert _SPEC.loader is not None
_SPEC.loader.exec_module(_MOD)
evaluate_rules = _MOD.evaluate_rules
_validate_config = _MOD._validate_config
_parse_name_status = _MOD._parse_name_status


def _base_config() -> dict:
    return {
        "gate": {"trailer": "Docs-Reviewed:"},
        "rules": [
            {
                "name": "test_cli",
                "on_modify": True,
                "when_changed": ["src/clihelp.rs"],
                "require_doc": ["CHANGELOG.md"],
                "hint": "the command line changed",
            }
        ],
    }


class TestEvaluateRulesOnModify(unittest.TestCase):
    """Five cases required by the task."""

    def test_m_only_no_doc_fails(self):
        """(a) An M-only change matching an on_modify rule with no doc edit FAILS."""
        config = _base_config()
        changed = [("M", "src/clihelp.rs")]
        commit_messages: list[str] = []
        failures = evaluate_rules(changed, commit_messages, config)
        self.assertEqual(len(failures), 1)
        self.assertIn("CHANGELOG.md", failures[0])

    def test_m_only_with_doc_passes(self):
        """(b) The same change WITH the required doc edited PASSES."""
        config = _base_config()
        changed = [
            ("M", "src/clihelp.rs"),
            ("M", "CHANGELOG.md"),
        ]
        commit_messages: list[str] = []
        failures = evaluate_rules(changed, commit_messages, config)
        self.assertEqual(failures, [])

    def test_m_only_with_trailer_passes(self):
        """(c) The same change with a Docs-Reviewed trailer PASSES."""
        config = _base_config()
        changed = [("M", "src/clihelp.rs")]
        commit_messages = ["Fix command line\n\nDocs-Reviewed: reviewed the change"]
        failures = evaluate_rules(changed, commit_messages, config)
        self.assertEqual(failures, [])

    def test_m_only_without_on_modify_passes(self):
        """(d) An M-only change matching a rule WITHOUT on_modify still passes,
        proving the default did not change."""
        config = {
            "gate": {"trailer": "Docs-Reviewed:"},
            "rules": [
                {
                    "name": "test_cli_default",
                    "when_changed": ["src/clihelp.rs"],
                    "require_doc": ["CHANGELOG.md"],
                    "hint": "the command line changed",
                }
            ],
        }
        changed = [("M", "src/clihelp.rs")]
        commit_messages: list[str] = []
        failures = evaluate_rules(changed, commit_messages, config)
        self.assertEqual(failures, [])

    def test_ad_triggering_still_works(self):
        """(e) A/D triggering still works as before."""
        config = _base_config()
        # A triggers
        failures = evaluate_rules([("A", "src/clihelp.rs")], [], config)
        self.assertEqual(len(failures), 1)
        # D triggers
        failures = evaluate_rules([("D", "src/clihelp.rs")], [], config)
        self.assertEqual(len(failures), 1)
        # A with doc edited passes
        failures = evaluate_rules(
            [("A", "src/clihelp.rs"), ("A", "CHANGELOG.md")],
            [],
            config,
        )
        self.assertEqual(failures, [])


class TestEvaluateRulesEdgeCases(unittest.TestCase):
    """Additional coverage for the on_modify implementation."""

    def test_test_paths_excluded_even_with_on_modify(self):
        """Test paths must stay excluded from triggering.

        The rule glob deliberately MATCHES the test path, so only the
        test-path exclusion keeps it from firing -- without that exclusion
        this test goes red.
        """
        config = _base_config()
        config["rules"][0]["when_changed"] = ["tests/*_tests.rs"]
        changed = [("M", "tests/cli_notty_tests.rs")]
        commit_messages: list[str] = []
        failures = evaluate_rules(changed, commit_messages, config)
        self.assertEqual(failures, [])

    def test_multiple_rules_mixed_on_modify(self):
        """Only rules with on_modify=true fire on M; others do not."""
        config = {
            "gate": {"trailer": "Docs-Reviewed:"},
            "rules": [
                {
                    "name": "cli_mod",
                    "on_modify": True,
                    "when_changed": ["src/clihelp.rs"],
                    "require_doc": ["CHANGELOG.md"],
                    "hint": "cli modified",
                },
                {
                    "name": "catalog_add",
                    "when_changed": ["assets/**"],
                    "require_doc": ["README.md"],
                    "hint": "catalog added",
                },
            ],
        }
        changed = [
            ("M", "src/clihelp.rs"),
            # Matches catalog_add's glob, so that rule is genuinely exercised:
            # it must NOT fire on a plain modification without on_modify.
            ("M", "assets/catalog.json"),
        ]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("cli_mod", failures[0])

    def test_on_modify_false_explicit_still_default(self):
        """Explicit on_modify = false behaves the same as omitting it."""
        config = {
            "gate": {"trailer": "Docs-Reviewed:"},
            "rules": [
                {
                    "name": "cli_explicit_false",
                    "on_modify": False,
                    "when_changed": ["src/clihelp.rs"],
                    "require_doc": ["CHANGELOG.md"],
                    "hint": "cli modified",
                }
            ],
        }
        changed = [("M", "src/clihelp.rs")]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(failures, [])


class TestEvaluateRulesRenameCopy(unittest.TestCase):
    """Rename (R) and copy (C) must trigger rules but must not satisfy require_doc."""

    def test_rename_triggers_rule_by_name(self):
        """A rename of a when_changed path must trigger the rule."""
        config = _base_config()
        changed = [("R", "src/clihelp.rs")]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("test_cli", failures[0])

    def test_copy_triggers_rule_by_name(self):
        """A copy of a when_changed path must trigger the rule."""
        config = _base_config()
        changed = [("C", "src/clihelp.rs")]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("test_cli", failures[0])

    def test_deletion_still_triggers_rule(self):
        """A deletion of a when_changed path must still trigger the rule (pinning)."""
        config = _base_config()
        changed = [("D", "src/clihelp.rs")]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("test_cli", failures[0])

    def test_rename_does_not_satisfy_require_doc(self):
        """Renaming the require_doc does NOT satisfy it (pinning)."""
        config = _base_config()
        changed = [
            ("R", "src/clihelp.rs"),
            ("R", "CHANGELOG.md"),
        ]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("test_cli", failures[0])

    def test_rename_with_doc_added_passes(self):
        """A cli rename with the required doc added passes."""
        config = _base_config()
        changed = [
            ("R", "src/clihelp.rs"),
            ("A", "CHANGELOG.md"),
        ]
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(failures, [])


class TestParseNameStatus(unittest.TestCase):
    """Parser-level tests for _parse_name_status."""

    def test_r100_rename(self):
        """R100<TAB>old/path<TAB>new/path -> both paths, each as 'R'."""
        output = "R100\told/path.py\tnew/path.py"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("R", "old/path.py"), ("R", "new/path.py")])

    def test_c75_copy(self):
        """C75<TAB>src.md<TAB>copy.md -> ('C', 'copy.md')."""
        output = "C75\tsrc.md\tcopy.md"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("C", "copy.md")])

    def test_m_single_path(self):
        """Plain M<TAB>path -> ('M', 'path')."""
        output = "M\tsrc/clihelp.rs"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("M", "src/clihelp.rs")])

    def test_a_single_path(self):
        """Plain A<TAB>path -> ('A', 'path')."""
        output = "A\tsome/file.py"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("A", "some/file.py")])

    def test_d_single_path(self):
        """Plain D<TAB>path -> ('D', 'path')."""
        output = "D\tdeleted/file.py"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("D", "deleted/file.py")])

    def test_blank_lines_skipped(self):
        """Blank lines in input are skipped."""
        output = "\nR100\told.py\tnew.py\n\nA\tfile.py\n"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("R", "old.py"), ("R", "new.py"), ("A", "file.py")])

    def test_composed_r_status_red(self):
        """Mixed block: R-status when_changed hit with no doc goes RED."""
        config = _base_config()
        output = "R100\told/routes.py\tsrc/clihelp.rs\nM\tother/file.py\n"
        changed = _parse_name_status(output)
        failures = evaluate_rules(changed, [], config)
        self.assertEqual(len(failures), 1)
        self.assertIn("test_cli", failures[0])


class TestReferencedPathsScan(unittest.TestCase):
    """Invariants layer: glob expansion, tombstones, extractor precision."""

    def _write(self, root: Path, rel: str, text: str) -> None:
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def test_glob_scan_targets_are_expanded(self):
        """docs/*.md style entries must scan every matching file."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write(root, "docs/one.md", "see src/nope.py")
            self._write(root, "docs/two.md", "all good here")
            fails = _MOD.check_referenced_paths(
                root, ["docs/*.md"], {}
            )
        self.assertEqual(len(fails), 1)
        self.assertIn("docs/one.md", fails[0])

    def test_ignore_tokens_tombstone(self):
        """A doc explaining a removal may name the removed file - but ONLY
        the listed tombstone is exempt, other dead paths still fail."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write(
                root, "docs/guide.md",
                "docs/STATUS.md was removed. Also see src/gone.py",
            )
            cfg = {"invariants": {"ignore_tokens": ["docs/STATUS.md"]}}
            fails = _MOD.check_referenced_paths(root, ["docs/guide.md"], cfg)
        self.assertEqual(len(fails), 1)
        self.assertIn("src/gone.py", fails[0])
        # Red half: without the tombstone the STATUS.md mention fails too.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write(
                root, "docs/guide.md",
                "docs/STATUS.md was removed. Also see src/gone.py",
            )
            fails = _MOD.check_referenced_paths(root, ["docs/guide.md"], {})
        self.assertEqual(len(fails), 2)

    def test_missing_scan_target_is_skipped(self):
        """A local-only (gitignored) doc absent from the tree is skipped."""
        with tempfile.TemporaryDirectory() as tmp:
            fails = _MOD.check_referenced_paths(Path(tmp), ["docs/AGENT_HANDOFF.md"], {})
        self.assertEqual(fails, [])

    def test_extractor_strips_symbol_suffix(self):
        toks = _MOD.extract_path_tokens(
            "wire it in src/daemon.rs::serve_client()"
        )
        self.assertEqual(toks, ["src/daemon.rs"])

    def test_extractor_ignores_hyphen_glued_prefix(self):
        """A repo prefix embedded in a home-dir slug is not a repo path."""
        toks = _MOD.extract_path_tokens(
            "read ~/.local/share/-home-x-src/memory/MEMORY.md at start"
        )
        self.assertEqual(toks, [])


class TestGitCommandErrorHandling(unittest.TestCase):
    """Git infrastructure failures must never be confused with rule violations."""

    def _capture(self, fn, args):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = fn(args)
        return code, out.getvalue(), err.getvalue()

    def test_nonexistent_base_ref_exits_git_error(self):
        """A bad --base ref should produce the new exit code with a clear message."""
        error = subprocess.CalledProcessError(
            128,
            ["git", "diff", "--name-status", "origin/no-such-ref...HEAD"],
        )
        error.stderr = "fatal: bad revision 'origin/no-such-ref'\n"

        with patch.object(_MOD.subprocess, "run", side_effect=error):
            code, _out, err = self._capture(
                _MOD.main, ["diff-gate", "--base", "origin/no-such-ref"]
            )
            self.assertEqual(code, _MOD.EXIT_GIT_ERROR)
            self.assertIn("diff", err)
            self.assertIn("origin/no-such-ref", err)
            self.assertNotIn("Traceback", err)

    def test_genuine_violation_still_exits_1(self):
        """A real rule violation must still exit 1."""
        mock_result_diff = MagicMock()
        mock_result_diff.stdout = "A\tsrc/clihelp.rs\n"
        mock_result_log = MagicMock()
        mock_result_log.stdout = "\x00"
        mock_result_ls_tree = MagicMock()
        mock_result_ls_tree.stdout = ""

        with patch.object(_MOD.subprocess, "run", side_effect=[mock_result_diff, mock_result_log, mock_result_ls_tree]):
            code, _out, err = self._capture(
                _MOD.main, ["diff-gate", "--base", "origin/HEAD"]
            )
            self.assertEqual(code, _MOD.EXIT_VIOLATION)

    def test_clean_run_still_exits_0(self):
        """A clean run must still exit 0."""
        mock_result_diff = MagicMock()
        mock_result_diff.stdout = ""
        mock_result_log = MagicMock()
        mock_result_log.stdout = "\x00"
        mock_result_ls_tree = MagicMock()
        mock_result_ls_tree.stdout = ""

        with patch.object(_MOD.subprocess, "run", side_effect=[mock_result_diff, mock_result_log, mock_result_ls_tree]):
            code, _out, err = self._capture(
                _MOD.main, ["diff-gate", "--base", "origin/HEAD"]
            )
            self.assertEqual(code, _MOD.EXIT_OK)


class TestConfigValidation(unittest.TestCase):
    """Tests for the _validate_config function."""

    def test_valid_config(self):
        """Test that a valid config passes validation."""
        valid_config = {
            "rules": [
                {
                    "name": "test-rule",
                    "when_changed": ["test/*"],
                    "require_doc": ["README.md"],
                    "hint": "Test rule",
                    "on_modify": True
                }
            ],
            "gate": {
                "trailer": "Docs-Reviewed:"
            },
            "invariants": {
                "referenced_paths_scan": ["file1.md", "file2.md"],
                "ignore_tokens": ["ignore.md"],
                "ignore_paths": ["gen/x.json"]
            }
        }
        # Should not raise an exception
        _validate_config(valid_config)

    def test_invalid_rule_name_type(self):
        """Test that non-string name in rule raises error."""
        invalid_config = {
            "rules": [
                {
                    "name": 123,
                    "when_changed": ["test/*"],
                    "require_doc": ["README.md"],
                    "hint": "Test rule",
                    "on_modify": True
                }
            ]
        }
        with self.assertRaisesRegex(ValueError, "rules\[0\].name must be a string"):
            _validate_config(invalid_config)

    def test_invalid_when_changed_type(self):
        """Test that non-string in when_changed raises error."""
        invalid_config = {
            "rules": [
                {
                    "name": "test-rule",
                    "when_changed": [123],
                    "require_doc": ["README.md"],
                    "hint": "Test rule",
                    "on_modify": True
                }
            ]
        }
        with self.assertRaisesRegex(ValueError, "rules\[0\].when_changed\[0\] must be a string"):
            _validate_config(invalid_config)

    def test_invalid_require_doc_type(self):
        """Test that non-string in require_doc raises error."""
        invalid_config = {
            "rules": [
                {
                    "name": "test-rule",
                    "when_changed": ["test/*"],
                    "require_doc": [123],
                    "hint": "Test rule",
                    "on_modify": True
                }
            ]
        }
        with self.assertRaisesRegex(ValueError, "rules\[0\].require_doc\[0\] must be a string"):
            _validate_config(invalid_config)

    def test_invalid_hint_type(self):
        """Test that non-string hint raises error."""
        invalid_config = {
            "rules": [
                {
                    "name": "test-rule",
                    "when_changed": ["test/*"],
                    "require_doc": ["README.md"],
                    "hint": 123,
                    "on_modify": True
                }
            ]
        }
        with self.assertRaisesRegex(ValueError, "rules\[0\].hint must be a string"):
            _validate_config(invalid_config)

    def test_invalid_on_modify_type(self):
        """Test that non-boolean on_modify raises error."""
        invalid_config = {
            "rules": [
                {
                    "name": "test-rule",
                    "when_changed": ["test/*"],
                    "require_doc": ["README.md"],
                    "hint": "Test rule",
                    "on_modify": "yes"
                }
            ]
        }
        with self.assertRaisesRegex(ValueError, "rules\[0\].on_modify must be a boolean"):
            _validate_config(invalid_config)

    def test_invalid_ignore_paths_entry_type(self):
        """Test that non-string in ignore_paths raises error."""
        invalid_config = {
            "invariants": {
                "referenced_paths_scan": [],
                "ignore_tokens": [],
                "ignore_paths": [123]
            }
        }
        with self.assertRaisesRegex(ValueError, "invariants.ignore_paths\[0\] must be a string"):
            _validate_config(invalid_config)


# ---------------------------------------------------------------------------
# Red-first integration tests.
# ---------------------------------------------------------------------------


def _init_repo(repo: Path) -> None:
    repo.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init"], cwd=repo, capture_output=True, text=True, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, capture_output=True, text=True, check=True)
    subprocess.run(["git", "config", "user.email", "test@test.com"], cwd=repo, capture_output=True, text=True, check=True)
    subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=repo, capture_output=True, text=True, check=True)
    subprocess.run(["git", "branch", "-M", "main"], cwd=repo, capture_output=True, text=True, check=True)


def _write(repo: Path, rel_path: str, content: str) -> None:
    full = repo / rel_path
    full.parent.mkdir(parents=True, exist_ok=True)
    full.write_text(content, encoding="utf-8")


def _git_commit(repo: Path, rel_path: str, content: str, message: str) -> None:
    _write(repo, rel_path, content)
    subprocess.run(["git", "add", rel_path], cwd=repo, capture_output=True, text=True, check=True)
    subprocess.run(["git", "commit", "-m", message], cwd=repo, capture_output=True, text=True, check=True)


def _get_head(repo: Path) -> str:
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=repo, capture_output=True, text=True, check=True,
    )
    return result.stdout.strip()


class TestDefectNonAsciiPaths(unittest.TestCase):
    def test_non_ascii_path_triggers_rule(self):
        """A change to docs/café.md must trigger a docs/** rule.

        Today the path comes back quoted from git, so the glob never fires.
        """
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            _git_commit(repo, "README.md", "# hello\n", "init")
            base_tip = _get_head(repo)

            subprocess.run(["git", "branch", "pr"], cwd=repo, capture_output=True, text=True, check=True)
            subprocess.run(["git", "checkout", "-q", "pr"], cwd=repo, capture_output=True, text=True, check=True)
            _git_commit(repo, "docs/café.md", "# café\n", "add café doc")
            subprocess.run(["git", "checkout", "-q", "main"], cwd=repo, capture_output=True, text=True, check=True)
            subprocess.run(["git", "merge", "pr", "--no-edit"], cwd=repo, capture_output=True, text=True, check=True)

            original_repo_root = _MOD.REPO_ROOT
            try:
                _MOD.REPO_ROOT = repo
                changed = _MOD._git_changed_base(base_tip)
            finally:
                _MOD.REPO_ROOT = original_repo_root

            config = {
                "gate": {"trailer": "Docs-Reviewed:"},
                "rules": [
                    {
                        "name": "docs",
                        "when_changed": ["docs/**"],
                        "require_doc": ["README.md"],
                        "hint": "a doc was added",
                    }
                ],
            }
            failures = _MOD.evaluate_rules(changed, [], config)
            self.assertEqual(len(failures), 1)
            self.assertIn("docs", failures[0])


class TestDefectGlobMidPattern(unittest.TestCase):
    def test_glob_double_star_mid_pattern(self):
        self.assertTrue(_MOD._glob_match("docs/x.md", "docs/**/*.md"))
        self.assertTrue(_MOD._glob_match("docs/a/b/x.md", "docs/**/*.md"))
        self.assertTrue(_MOD._glob_match("a/b", "a/**/b"))
        self.assertTrue(_MOD._glob_match("a/x/y/b", "a/**/b"))
        self.assertFalse(_MOD._glob_match("a/x/y/b", "a/*/b"))
        self.assertTrue(_MOD._glob_match("a", "a/**"))


class TestParseNameStatusPreservesWhitespace(unittest.TestCase):
    def test_parse_name_status_preserves_trailing_whitespace(self):
        """NUL-mode output with a path that has trailing space must preserve it."""
        output = "M\x00README.md \x00"
        changed = _parse_name_status(output)
        self.assertEqual(changed, [("M", "README.md ")])


class TestDiffNameStatusZRequiresBaseRef(unittest.TestCase):
    def test_diff_name_status_z_requires_base_ref(self):
        """diff_name_status_z with base_ref=None must raise ValueError."""
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            _init_repo(repo)
            _git_commit(repo, "README.md", "# hello\n", "init")
            with self.assertRaisesRegex(ValueError, "base_ref is required when cached=False"):
                _MOD.diff_name_status_z(repo, base_ref=None, cached=False)


def test_two_scoped_trailers_waive_both_rules():
    """A commit with two scoped Docs-Reviewed trailers waives both rules."""
    config = {
        "gate": {"trailer": "Docs-Reviewed:"},
        "rules": [
            {
                "name": "changelog",
                "on_modify": True,
                "when_changed": ["src/clihelp.rs"],
                "require_doc": ["CHANGELOG.md"],
                "hint": "a route module was modified",
            },
            {
                "name": "readme",
                "on_modify": True,
                "when_changed": ["src/clihelp.rs"],
                "require_doc": ["README.md"],
                "hint": "readme updated",
            },
        ],
    }
    changed = [("M", "src/clihelp.rs")]
    commit_messages = [
        "Fix cli\n\n"
        "Docs-Reviewed: [changelog] no user-visible change\n"
        "Docs-Reviewed: [readme] internal only",
    ]
    failures = evaluate_rules(changed, commit_messages, config)
    assert failures == []


def test_unrelated_commit_trailer_waives_nothing():
    """An unrelated commit's trailer waives nothing."""
    config = _base_config()
    changed = [("M", "src/clihelp.rs")]
    commit_messages = ["Fix something else\n\nDocs-Reviewed: [test_cli] some reason"]
    failures = evaluate_rules(
        changed, commit_messages, config, commit_paths=[{"other/file.py"}]
    )
    assert len(failures) == 1


def test_related_commit_trailer_waives():
    """A related commit's trailer waives the rule."""
    config = _base_config()
    changed = [("M", "src/clihelp.rs")]
    commit_messages = ["Fix something else\n\nDocs-Reviewed: [test_cli] some reason"]
    failures = evaluate_rules(
        changed, commit_messages, config,
        commit_paths=[{"src/clihelp.rs"}],
    )
    assert failures == []


def test_log_trailer_usage_prints_every_trailer():
    """_log_trailer_usage must emit one line per usable scoped trailer."""
    commits = [
        (
            "abcd1234",
            "Alice <alice@example.com>",
            "Fix cli\n\n"
            "Docs-Reviewed: [test_cli] a\n"
            "Docs-Reviewed: [readme] b",
        )
    ]
    out = io.StringIO()
    with redirect_stdout(out):
        _MOD._log_trailer_usage(commits, "Docs-Reviewed:")
    lines = [line for line in out.getvalue().splitlines() if line.strip()]
    assert len(lines) == 2
    assert any("[test_cli] a" in line for line in lines)
    assert any("[readme] b" in line for line in lines)


def test_ignore_paths_never_triggers_or_satisfies():
    """Generated catalogue paths in ignore_paths never trip a rule."""
    config = _base_config()
    config["invariants"] = {"ignore_paths": ["assets/catalog.json"]}
    config["rules"][0]["when_changed"] = ["assets/catalog.json", "src/clihelp.rs"]
    changed = [("M", "assets/catalog.json")]
    failures = evaluate_rules(changed, [], config)
    assert failures == []


def test_a_moved_file_triggers_with_its_old_path():
    """A file moved out of src/ is a change under src/."""
    for text in ("R100\0src/cell.rs\0cell.rs\0", "R100\tsrc/cell.rs\tcell.rs\n"):
        changed = _parse_name_status(text)
        assert sorted(changed) == [("R", "cell.rs"), ("R", "src/cell.rs")], changed
        config = _base_config()
        config["rules"][0]["when_changed"] = ["src/**"]
        assert len(evaluate_rules(changed, [], config)) == 1
    assert _parse_name_status("C100\0src/a.rs\0b.rs\0") == [("C", "b.rs")]


def test_a_rule_without_a_trigger_is_a_config_error():
    for bad in ({"name": "x"}, {"name": "x", "when_changed": []}):
        try:
            _validate_config({"rules": [bad]})
        except ValueError as e:
            assert "can never fire" in str(e)
        else:
            raise AssertionError(f"accepted {bad}")


def test_a_mistyped_trigger_does_not_resolve_but_a_deleted_one_does():
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp) / "repo"
        _init_repo(repo)
        (repo / "src").mkdir()
        _git_commit(repo, "src/protocol.rs", "x\n", "init")
        assert _MOD._rule_trigger_resolves(repo, "src/protocol.rs")
        assert not _MOD._rule_trigger_resolves(repo, "src/protcol.rs")
        (repo / "src" / "protocol.rs").unlink()
        assert _MOD._rule_trigger_resolves(repo, "src/protocol.rs")


def test_a_scope_that_is_not_closed_waives_nothing():
    config = _base_config()
    changed = [("M", "src/clihelp.rs")]
    assert len(evaluate_rules(changed, ["x\n\nDocs-Reviewed: [test_cli no change"], config)) == 1


def load_tests(loader, tests, pattern):
    """unittest finds only classes by itself; add the test functions above."""
    for name, func in sorted(globals().items()):
        if name.startswith("test_") and callable(func):
            tests.addTest(unittest.FunctionTestCase(func))
    return tests


if __name__ == "__main__":
    unittest.main()
