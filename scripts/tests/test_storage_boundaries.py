"""Ensure storage boundaries reject bypasses without mistaking test fixtures for production."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_storage_boundaries import CORE, STORAGE, TENANT_OWNER, path_violation, repository_violations, violations


class StorageBoundaryTests(unittest.TestCase):
    def check(self, path, source):
        return violations(path, source.encode())

    def test_store_alias_and_inline_path_are_rejected(self):
        for source in ["use crate::storage::ResponseStore as Store;", "fn x() { crate::storage::ConversationStore::disabled(); }"]:
            self.assertTrue(self.check(CORE + "executor/prepare.rs", source))

    def test_typed_handler_and_store_owner_are_allowed(self):
        self.assertFalse(self.check(CORE + "executor/prepare.rs", "use crate::executor::ResponseHandler;"))
        self.assertFalse(self.check(CORE + "executor/modes/response.rs", "use crate::storage::ResponseStore;"))

    def test_sql_and_json_aliases_cannot_bypass_ownership(self):
        self.assertTrue(self.check(CORE + "executor/prepare.rs", "use sqlx::query as execute;"))
        self.assertTrue(self.check(STORAGE + "response.rs", "use serde_json::from_str as decode;"))
        self.assertFalse(self.check(STORAGE + "types/item.rs", "use serde_json::from_str;"))
        self.assertFalse(self.check(CORE + "types/error.rs", "use sqlx::Error;"))
        self.assertTrue(self.check(CORE + "executor/prepare.rs", "use sqlx::{ /* alias */ query as run };"))

    def test_history_codec_check_includes_nested_modules(self):
        for path in ["response/background.rs", "conversation/nested/write.rs", "models/item/history.rs"]:
            with self.subTest(path=path):
                owner = STORAGE + path
                self.assertTrue(self.check(owner, "use crate::utils::common::serialize_to_string;"))
                self.assertFalse(self.check(owner, "use crate::storage::types::response::encode_history;"))
        self.assertFalse(self.check(STORAGE + "models/file_search/sqlite_vec.rs", "use serde_json::to_string;"))

    def test_parallel_checkpoint_and_store_operations_are_rejected(self):
        self.assertTrue(self.check(CORE + "executor/session.rs", "struct ResponseCheckpoint {}"))
        for method in ["persist_if_version", "rehydrate_snapshot"]:
            self.assertTrue(self.check(STORAGE + "response.rs", f"fn {method}() {{}}"))

    def test_nested_store_operations_cannot_add_parallel_entry_points(self):
        for path, owner in [
            ("response/background.rs", "ResponseStore"),
            ("conversation/nested/write.rs", "ConversationStore"),
        ]:
            for method in ("persist_if_version", "rehydrate_snapshot"):
                with self.subTest(path=path, method=method):
                    source = f"impl {owner} {{ fn {method}(&self) {{}} }}"
                    self.assertEqual(
                        self.check(STORAGE + path, source),
                        [f"1: extend the existing persist/rehydrate operation instead of adding {method}"],
                    )
            canonical = f"impl {owner} {{ fn persist(&self) {{}} fn rehydrate(&self) {{}} }}"
            self.assertFalse(self.check(STORAGE + path, canonical))
        unrelated = "fn rehydrate_snapshot() {}"
        self.assertFalse(self.check(STORAGE + "models/response/nested.rs", unrelated))
        self.assertFalse(self.check(STORAGE + "response_cache/read.rs", unrelated))

    def test_comments_strings_and_test_fixtures_are_excluded(self):
        source = '// sqlx ResponseStore\nfn live() { let text = "ResponseStore"; }\n#[cfg(test)] mod tests { use sqlx::query; }'
        self.assertFalse(self.check(CORE + "executor/prepare.rs", source))
        self.assertFalse(self.check(CORE + "executor/tests/fixture.rs", "use sqlx::query;"))

    def test_cleanup_609_rust_source_backups_never_reenter_the_repository(self):
        for path in ["src/response.rs.bak", "crates/core/tests/replay.rs.bak3", "src/stream.rs~"]:
            self.assertIn("Rust source backups", path_violation(path))
        for path in ["tests/replay.rs", "fixture.bak", "snapshot.rs.expected"]:
            self.assertIsNone(path_violation(path))

    def test_repository_scan_finds_tracked_backups_without_cargo(self):
        # A git hook exports its own worktree/index paths; the fixture must use its own repository.
        local_git_env = subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True).splitlines()
        environment = {key: value for key, value in os.environ.items() if key not in local_git_env}
        with patch.dict(os.environ, environment, clear=True), tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "-q", directory], check=True)
            (root / ".gitignore").write_text("ignored.rs.bak\n")
            for name in ["main.rs.bak3", "ignored.rs.bak", "recording.rs.expected"]:
                (root / name).write_text("fixture\n")
            subprocess.run(["git", "add", "main.rs.bak3"], cwd=root, check=True)
            self.assertEqual(repository_violations(root), ["main.rs.bak3: do not commit Rust source backups"])

    def test_cleanup_615_rejects_second_default_tenant_definition(self):
        old = 'const DEFAULT_TENANT_ID: &str = "default_tenant";'
        caller = "crates/agentic-server/src/handler/http/conversation_items.rs"
        self.assertTrue(self.check(caller, old))
        self.assertFalse(self.check(caller, "use agentic_core::types::DEFAULT_TENANT_ID;"))
        self.assertFalse(self.check(TENANT_OWNER, old))

    def test_cleanup_617_keeps_file_search_sql_in_the_model(self):
        old = 'fn select() { sqlx::query("SELECT id FROM files"); }'
        for path in [STORAGE + "file_search.rs", CORE + "tool/file_search/sqlite_vec/search.rs"]:
            self.assertTrue(self.check(path, old))
        self.assertFalse(self.check(STORAGE + "models/file_search.rs", old))

    def test_malformed_syntax_fails_closed(self):
        self.assertTrue(self.check(CORE + "executor/prepare.rs", "fn broken("))

    def test_configuration_that_can_run_in_production_is_checked(self):
        self.assertTrue(self.check(CORE + "executor/prepare.rs", '#[cfg(any(test, unix))] fn x() { sqlx::query("SELECT 1"); }'))


if __name__ == "__main__":
    unittest.main()
