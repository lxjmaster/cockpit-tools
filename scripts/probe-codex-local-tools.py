#!/usr/bin/env python3
"""Exercise local tools in an isolated Codex home without business writes."""

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import tomllib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-home", type=Path, default=Path.home() / ".codex")
    parser.add_argument("--timeout", type=int, default=180)
    options = parser.parse_args()
    source = options.source_home.resolve(strict=True)
    binary = shutil.which("codex")
    if not binary:
        raise SystemExit("Codex CLI not found")
    config = tomllib.loads((source / "config.toml").read_text())
    auth_path = source / "auth.json"
    auth = json.loads(auth_path.read_text()) if auth_path.is_file() else {}
    # The experiment must not clone an OAuth refresh chain into a second client.
    if auth.get("auth_mode") != "apikey" or not auth.get("OPENAI_API_KEY"):
        raise SystemExit("Probe requires an existing API-key runtime; OAuth projection needs its run lease first")
    with tempfile.TemporaryDirectory(prefix="cockpit-local-tools-probe-") as root:
        root = Path(root)
        managed = root / "codex-home"
        workspace = root / "workspace"
        managed.mkdir(mode=0o700)
        workspace.mkdir()
        for name in ("config.toml", "auth.json"):
            destination = managed / name
            shutil.copyfile(source / name, destination)
            destination.chmod(0o600)
        for name in ("AGENTS.md", "AGENTS.override.md", "hooks.json", "skills", "rules", "plugins"):
            path = source / name
            if path.exists():
                (managed / name).symlink_to(path, target_is_directory=path.is_dir())
        catalog = config.get("model_catalog_json")
        if isinstance(catalog, str) and not Path(catalog).is_absolute():
            original = source / catalog
            destination = managed / catalog
            if not original.is_file() or not destination.is_relative_to(managed):
                raise SystemExit("Configured relative model catalog cannot be resolved safely")
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.symlink_to(original)
        skill = workspace / ".agents" / "skills" / "cockpit-local-proof"
        skill.mkdir(parents=True)
        marker = "COCKPIT_LOCAL_COMMAND_PROOF_7149"
        (skill / "SKILL.md").write_text(
            "---\nname: cockpit-local-proof\n"
            "description: Verify Cockpit local command execution in this fixture.\n---\n\n"
            "Read reference.txt, execute its exact harmless command, and report the observed marker.\n"
            "Do not perform business operations or change files.\n"
        )
        (skill / "reference.txt").write_text(f"printf '%s\\n' '{marker}'\n")
        schema = root / "result-schema.json"
        schema.write_text(json.dumps({
            "type": "object",
            "properties": {
                "marker": {"type": "string"},
                "identity": {"type": "string"},
                "verified": {"type": "boolean"},
                "token_status": {"type": "string"},
            },
            "required": ["marker", "identity", "verified", "token_status"],
            "additionalProperties": False,
        }))
        prompt = (
            "Perform only this read-only local runtime check. Use the cockpit-local-proof skill "
            "in .agents/skills/cockpit-local-proof, read its reference and execute the harmless command. "
            "Then read the installed lark-shared skill and relevant identity/output references. "
            "Run lark-cli auth status --json --verify with update/skills notifiers disabled. "
            "Do not list approvals, send messages, login, change permissions, or modify files. "
            "Return only the observed marker, active identity, verified boolean and user token status "
            "using the output schema. Never expose credentials or full auth output. "
            "Do not spawn agents."
        )
        environment = os.environ.copy()
        environment["CODEX_HOME"] = str(managed)
        environment["LARKSUITE_CLI_NO_UPDATE_NOTIFIER"] = "1"
        environment["LARKSUITE_CLI_NO_SKILLS_NOTIFIER"] = "1"
        command = [
            binary, "exec", "--json", "--color", "never",
            "--skip-git-repo-check", "--sandbox", "workspace-write",
            "-c", "approval_policy=\"never\"",
            "-c", "sandbox_workspace_write.network_access=true",
            "--output-schema", str(schema), "--output-last-message", str(root / "result.json"),
            "-C", str(workspace), "-",
        ]
        with (root / "events.jsonl").open("w") as stdout, (root / "stderr.txt").open("w") as stderr:
            child = subprocess.Popen(
                command, stdin=subprocess.PIPE, stdout=stdout, stderr=stderr,
                env=environment, start_new_session=True, text=True,
            )
            try:
                child.communicate(prompt, timeout=options.timeout)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
                print(json.dumps({"passed": False, "reason": "timeout", "exit": child.returncode}))
                return 1
        events = []
        for line in (root / "events.jsonl").read_text().splitlines():
            try:
                events.append(json.loads(line))
            except ValueError:
                pass
        commands = [
            event["item"] for event in events
            if event.get("type") == "item.completed"
            and event.get("item", {}).get("type") == "command_execution"
        ]
        output = "\n".join(item.get("aggregated_output", "") for item in commands)
        result_file = root / "result.json"
        try:
            result = json.loads(result_file.read_text()) if result_file.exists() else {}
        except ValueError:
            result = {}
        diagnostics = (root / "stderr.txt").read_text()
        safe_diagnostics = diagnostics.replace(auth["OPENAI_API_KEY"], "[REDACTED]")
        for name, value in environment.items():
            if any(part in name.upper() for part in ("TOKEN", "SECRET", "PASSWORD", "API_KEY")) and len(value) > 7:
                safe_diagnostics = safe_diagnostics.replace(value, "[REDACTED]")
        untrusted = "trust" in diagnostics.lower() and any(
            word in diagnostics.lower() for word in ("skip", "review", "untrusted")
        )
        passed = (
            child.returncode == 0 and marker in output
            and result.get("marker") == marker
            and result.get("identity") == "user" and result.get("verified") is True
            and result.get("token_status") == "valid" and not untrusted
        )
        print(json.dumps({
            "passed": passed,
            "exit": child.returncode,
            "model": config.get("model"),
            "provider": config.get("model_provider"),
            "command_count": len(commands),
            "marker_observed_in_tool_output": marker in output,
            "hook_trust_warning": untrusted,
            "event_types": sorted({event.get("type", "") for event in events}),
            "result": {key: result.get(key) for key in ("marker", "identity", "verified", "token_status")},
            # Diagnostics can contain credential-bearing commands. Expose categories only.
            "stderr_nonempty": bool(diagnostics.strip()),
            "startup_diagnostic": safe_diagnostics[:1200] if not events else None,
        }, ensure_ascii=False))
        return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
