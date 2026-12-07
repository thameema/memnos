"""Tests for cross-project transcript isolation in Tommy's post-run capture."""
import os
import time
from pathlib import Path

from tommy import cli


def _write_file(path: Path, text: str, mtime: float) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    os.utime(path, (mtime, mtime))
    return path


def test_claude_transcript_ignores_newer_unrelated_project(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_a = tmp_path / "repos" / "payments-sync"
    ws_b = tmp_path / "repos" / "auth-redesign"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)

    slug_a = cli._claude_project_slugs(ws_a)[0]
    slug_b = cli._claude_project_slugs(ws_b)[0]

    run_start = time.time()
    older_a = _write_file(
        tmp_path / ".claude" / "projects" / slug_a / "old.jsonl",
        '{"role":"user","content":"stale payments-sync turn"}\n',
        run_start - 120,
    )
    current_a = _write_file(
        tmp_path / ".claude" / "projects" / slug_a / "curr.jsonl",
        '{"role":"user","content":"current payments-sync turn"}\n',
        run_start + 5,
    )
    # Another project wrote a NEWER transcript right after our run — must NEVER be picked!
    _write_file(
        tmp_path / ".claude" / "projects" / slug_b / "other.jsonl",
        '{"role":"user","content":"unrelated auth-redesign secret"}\n',
        run_start + 20,
    )

    picked = cli._find_latest_claude_transcript(cwd=ws_a, since_ts=run_start)
    assert picked == current_a
    assert picked != older_a


def test_claude_transcript_returns_none_when_only_other_project_or_stale(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_a = tmp_path / "repos" / "payments-sync"
    ws_b = tmp_path / "repos" / "auth-redesign"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)

    slug_a = cli._claude_project_slugs(ws_a)[0]
    slug_b = cli._claude_project_slugs(ws_b)[0]

    run_start = time.time()
    # Stale transcript in our own project (before run_start)
    _write_file(
        tmp_path / ".claude" / "projects" / slug_a / "stale.jsonl",
        '{"role":"user","content":"old"}\n',
        run_start - 60,
    )
    # Fresh transcript in a different project
    _write_file(
        tmp_path / ".claude" / "projects" / slug_b / "fresh-other.jsonl",
        '{"role":"user","content":"other project"}\n',
        run_start + 10,
    )

    assert cli._find_latest_claude_transcript(cwd=ws_a, since_ts=run_start) is None


def test_agy_transcript_ignores_newer_unrelated_workspace(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_a = tmp_path / "repos" / "payments-sync"
    ws_b = tmp_path / "repos" / "auth-redesign"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)

    run_start = time.time()
    ours = _write_file(
        tmp_path / ".gemini" / "antigravity-cli" / "brain" / "conv-a"
        / ".system_generated" / "logs" / "transcript.jsonl",
        f'{{"workspace":"{ws_a.resolve()}","content":"AcmeApp fix"}}\n',
        run_start + 5,
    )
    # Newer unrelated conversation in another project must NEVER be selected
    _write_file(
        tmp_path / ".gemini" / "antigravity" / "brain" / "conv-b"
        / ".system_generated" / "logs" / "transcript.jsonl",
        f'{{"workspace":"{ws_b.resolve()}","content":"unrelated project data"}}\n',
        run_start + 30,
    )

    picked = cli._find_latest_agy_transcript(cwd=ws_a, since_ts=run_start, run_id="run-123")
    assert picked == ours


def test_agy_transcript_returns_none_when_no_matching_workspace_or_run_id(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_a = tmp_path / "repos" / "payments-sync"
    ws_b = tmp_path / "repos" / "auth-redesign"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)

    run_start = time.time()
    _write_file(
        tmp_path / ".gemini" / "antigravity-cli" / "brain" / "conv-b"
        / ".system_generated" / "logs" / "transcript.jsonl",
        f'{{"workspace":"{ws_b.resolve()}","content":"other repo"}}\n',
        run_start + 15,
    )
    assert cli._find_latest_agy_transcript(cwd=ws_a, since_ts=run_start, run_id="run-999") is None


def test_post_run_capture_skips_unrelated_project_transcript(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_a = tmp_path / "repos" / "payments-sync"
    ws_b = tmp_path / "repos" / "auth-redesign"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)

    slug_b = cli._claude_project_slugs(ws_b)[0]
    run_start = time.time()
    _write_file(
        tmp_path / ".claude" / "projects" / slug_b / "other.jsonl",
        '{"role":"user","content":"do not leak auth-redesign"}\n',
        run_start + 5,
    )

    class _Client:
        def __init__(self):
            self.ingested = []
            self.remembered = []

        def ingest_file(self, filename, text, extract):
            self.ingested.append((filename, text))

        def consolidate(self):
            pass

        def remember(self, text, **kwargs):
            self.remembered.append(text)

    client = _Client()
    cfg = type("C", (), {"harness": "claude", "tommy_ns": "proj:payments-sync"})()
    cli._post_run_capture(client, cfg, "run-iso", "payments-sync", cwd=ws_a, since_ts=run_start)
    assert client.ingested == [], "must never ingest another project's transcript"
    assert any("transcript_ingested=False" in r for r in client.remembered)


def test_agy_transcript_cwd_requires_path_boundary(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    ws_short = tmp_path / "repos" / "app"
    ws_prefix_sibling = tmp_path / "repos" / "app-two"
    ws_short.mkdir(parents=True)
    ws_prefix_sibling.mkdir(parents=True)

    run_start = time.time()
    _write_file(
        tmp_path / ".gemini" / "antigravity-cli" / "brain" / "conv-sibling"
        / ".system_generated" / "logs" / "transcript.jsonl",
        f'{{"workspace":"{ws_prefix_sibling.resolve()}","content":"sibling repo"}}\n',
        run_start + 10,
    )
    assert cli._find_latest_agy_transcript(cwd=ws_short, since_ts=run_start) is None

    # Subpath inside ws_short MUST still match
    inside = _write_file(
        tmp_path / ".gemini" / "antigravity-cli" / "brain" / "conv-inside"
        / ".system_generated" / "logs" / "transcript.jsonl",
        f'{{"file":"{ws_short.resolve()}/src/main.py","content":"real repo"}}\n',
        run_start + 12,
    )
    assert cli._find_latest_agy_transcript(cwd=ws_short, since_ts=run_start) == inside
