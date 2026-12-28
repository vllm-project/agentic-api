"""Check storage ownership without compiling Rust (also run by pre-commit)."""

import re
import subprocess
import sys
from pathlib import Path

from check_rust_file_sizes import PARSER, dedicated_test, test_ranges


CORE = "crates/agentic-server-core/src/"
STORAGE = CORE + "storage/"
STORE_OWNERS = {
    CORE + "executor/modes/response.rs", CORE + "executor/modes/conversation.rs",
    CORE + "executor/modes/agent_sessions.rs",
    CORE + "lib.rs", CORE + "executor/request.rs",  # Public exports and dependency construction.
    CORE + "test_support.rs",  # Shared test fixture, not a production request path.
}
# #617 moved the SQL out of these service/provider files, not just into a different storage file.
FILE_SEARCH_SERVICE = STORAGE + "file_search.rs"
HISTORY_STORE_MODULES = (STORAGE + "response", STORAGE + "conversation", STORAGE + "agent")
HISTORY_CODEC_MODULES = HISTORY_STORE_MODULES + tuple(
    STORAGE + name for name in ("models/response", "models/conversation", "models/item", "models/agent_session", "models/agent_session_request")
)
TENANT_OWNER = CORE + "types/conversations.rs"
RUST_BACKUP = re.compile(r"\.rs(?:\.(?:bak[0-9]*|orig|rej)|~)$")


def path_violation(path):
    # #609 removed tracked .rs.bak/.rs.bakN files, which Cargo and Clippy never see.
    if RUST_BACKUP.search(path):
        return "do not commit Rust source backups"
    return None


JSON_READERS = {"serde_json", "serialize_to_string"}
QUERY_APIS = {b"query", b"query_as", b"query_scalar", b"raw_sql", b"QueryBuilder"}


def identifiers(node):
    if node.type in {"identifier", "type_identifier"}:
        return {node.text}
    return {name for child in node.named_children for name in identifiers(child)}


def in_modules(path, modules):
    return any(path == module + ".rs" or path.startswith(module + "/") for module in modules)


def violations(path, source):
    """Return diagnostics for executable syntax, excluding complete test-only items."""
    parts = Path(path).parts
    if (dedicated_test(path) or any(part.endswith("_tests") for part in parts)
            or Path(path).stem.endswith("_tests") or "/src/" not in path):
        return []
    tree = PARSER.parse(source)
    if tree.root_node.has_error:
        return ["cannot parse Rust; fix syntax or update the pinned grammar"]
    tests = list(test_ranges(tree.root_node))
    errors = set()
    check_history_codec = in_modules(path, HISTORY_CODEC_MODULES)
    check_history_entry_points = in_modules(path, HISTORY_STORE_MODULES)

    def visit(node):
        if any(start <= node.start_byte and node.end_byte <= end for start, end in tests):
            return
        if node.type in {"line_comment", "block_comment", "string_literal", "raw_string_literal"}:
            return
        row = node.start_point.row + 1
        if node.type in {"identifier", "type_identifier"}:
            text = node.text.decode()
            if text in {"ResponseStore", "ConversationStore", "AgentStore"} and not (path.startswith(STORAGE) or path in STORE_OWNERS):
                errors.add(f"{row}: use executor handlers; history stores belong to executor/modes")
            if text in JSON_READERS and check_history_codec:
                errors.add(f"{row}: stored JSON conversions belong in storage/types")
        if node.type in {"use_declaration", "scoped_identifier", "scoped_type_identifier"} and (
                not path.startswith(STORAGE) or path == FILE_SEARCH_SERVICE):
            names = identifiers(node)
            if b"sqlx" in names and names & QUERY_APIS:
                errors.add(f"{row}: SQL belongs in storage; call the owning typed API")
        if node.type in {"const_item", "static_item"} and path != TENANT_OWNER:
            name = node.child_by_field_name("name")
            if name is not None and name.text == b"DEFAULT_TENANT_ID":
                errors.add(f"{row}: import the shared DEFAULT_TENANT_ID from core types (#615)")
        if node.type == "struct_item":
            name = node.child_by_field_name("name").text.decode()
            if name == "ResponseCheckpoint" and path != STORAGE + "types/response.rs":
                errors.add(f"{row}: extend storage/types::ResponseCheckpoint instead of defining another checkpoint")
        if node.type == "function_item" and check_history_entry_points:
            name = node.child_by_field_name("name").text.decode()
            if (name.startswith("persist") and name != "persist") or (name.startswith("rehydrate") and name != "rehydrate"):
                errors.add(f"{row}: extend the existing persist/rehydrate operation instead of adding {name}")
        for child in node.named_children:
            visit(child)

    visit(tree.root_node)
    return sorted(errors)


def repository_violations(root):
    paths = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "*.rs", "*.rs.*", "*.rs~"],
        cwd=root,
    )
    failures = []
    for path in sorted(set(paths.decode().split("\0")) - {""}):
        file = root / path
        if not file.is_file():
            continue
        if message := path_violation(path):
            failures.append(f"{path}: {message}")
        elif path.endswith(".rs"):
            failures.extend(f"{path}:{message}" for message in violations(path, file.read_bytes()))
    return failures


def main():
    failures = repository_violations(Path(__file__).resolve().parents[1])
    for failure in failures:
        print(failure, file=sys.stderr)
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
