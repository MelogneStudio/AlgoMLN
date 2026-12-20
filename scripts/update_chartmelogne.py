#!/usr/bin/env python3
"""Update vendored ChartMelogne Rust crates from the latest GitHub release.

Replaces `vendor/chartmelogne-rs/` with `LICENSE`, `VERSION`, and
`crates/{core,render,slint}` from the release source zipball, then commits
the change as `chore: update chartmelogne to vX.X.X`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath

REPO = "WTRMLNv1/ChartMelogne"
API_BASE = f"https://api.github.com/repos/{REPO}"
CRATES = ("core", "render", "slint")
TAG_RE = re.compile(r"^v?[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$")
USER_AGENT = "AlgoMLN-update-chartmelogne"


def fetch_json(url: str) -> dict:
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": USER_AGENT,
        },
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def download_file(url: str, dest: Path) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=60) as resp, dest.open("wb") as out:
        shutil.copyfileobj(resp, out)


def safe_rel_path(parts: tuple[str, ...]) -> PurePosixPath | None:
    if not parts:
        return None
    for part in parts:
        if part in ("", ".", "..") or "\\" in part or ":" in part or "\x00" in part:
            return None
    return PurePosixPath(*parts)


def extract_vendor(zip_path: Path, staging_dir: Path) -> None:
    with zipfile.ZipFile(zip_path) as zf:
        entries = [i for i in zf.infolist() if not i.is_dir()]
        if not entries:
            raise RuntimeError("Release zipball is empty")

        root_prefix = entries[0].filename.split("/", 1)[0]
        if not root_prefix or root_prefix in (".", ".."):
            raise RuntimeError(f"Unexpected zipball root directory: {root_prefix!r}")

        license_bytes: bytes | None = None
        root_license_bytes: bytes | None = None
        extracted = 0

        for info in entries:
            # Skip symlinks (Unix external_attr top nibble == 0xA).
            if (info.external_attr >> 16) & 0o170000 == 0o120000:
                continue

            parts = PurePosixPath(info.filename).parts
            if len(parts) < 2 or parts[0] != root_prefix:
                continue

            rel_parts = parts[1:]
            if rel_parts == ("chartmelogne-rs", "LICENSE"):
                license_bytes = zf.read(info)
                continue
            if rel_parts == ("LICENSE",):
                root_license_bytes = zf.read(info)
                continue

            if (
                len(rel_parts) >= 4
                and rel_parts[0] == "chartmelogne-rs"
                and rel_parts[1] == "crates"
                and rel_parts[2] in CRATES
            ):
                dest_rel = safe_rel_path(rel_parts[1:])
                if dest_rel is None:
                    raise RuntimeError(f"Unsafe path in zipball: {info.filename!r}")
                target = (staging_dir / Path(*dest_rel.parts)).resolve()
                staging_resolved = staging_dir.resolve()
                if not target.is_relative_to(staging_resolved):
                    raise RuntimeError(f"Zipball path escapes staging dir: {info.filename!r}")
                target.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(info) as src, target.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                extracted += 1

    if extracted == 0:
        raise RuntimeError("No chartmelogne-rs crates found in release zipball")

    final_license = license_bytes if license_bytes is not None else root_license_bytes
    if final_license is None:
        raise RuntimeError("LICENSE file not found in release zipball")
    (staging_dir / "LICENSE").write_bytes(final_license)

    for crate in CRATES:
        manifest = staging_dir / "crates" / crate / "Cargo.toml"
        if not manifest.is_file():
            raise RuntimeError(f"Missing expected crate manifest: crates/{crate}/Cargo.toml")


def replace_dir_atomically(staging_dir: Path, target_dir: Path) -> None:
    target_dir.parent.mkdir(parents=True, exist_ok=True)
    backup_dir = target_dir.with_name(f"{target_dir.name}.bak-{os.getpid()}")
    if backup_dir.exists():
        shutil.rmtree(backup_dir)

    had_target = target_dir.exists()
    if had_target:
        target_dir.rename(backup_dir)
    try:
        staging_dir.rename(target_dir)
    except Exception:
        if had_target and backup_dir.exists() and not target_dir.exists():
            backup_dir.rename(target_dir)
        raise
    else:
        if backup_dir.exists():
            shutil.rmtree(backup_dir)


def run_git(repo_root: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=repo_root,
        text=True,
        capture_output=True,
        check=check,
    )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Replace vendor/chartmelogne-rs with the latest ChartMelogne release and commit it."
    )
    parser.add_argument("--tag", help="Specific release tag (default: latest release)")
    parser.add_argument("--force", action="store_true", help="Re-vendor even if VERSION matches")
    parser.add_argument("--dry-run", action="store_true", help="Check release version without modifying files")
    parser.add_argument("--no-commit", action="store_true", help="Update files without creating a git commit")
    parser.add_argument("--zip", dest="zip_path", type=Path, help="Use a local release zipball instead of downloading")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    vendor_dir = repo_root / "vendor" / "chartmelogne-rs"
    version_file = vendor_dir / "VERSION"
    current_version = version_file.read_text(encoding="utf-8").strip() if version_file.is_file() else None

    if args.zip_path is not None:
        if not args.tag:
            parser.error("--tag is required when using --zip")
        tag = args.tag.strip()
        zipball_url = None
    else:
        endpoint = f"{API_BASE}/releases/tags/{args.tag}" if args.tag else f"{API_BASE}/releases/latest"
        try:
            release = fetch_json(endpoint)
        except urllib.error.HTTPError as exc:
            print(f"error: GitHub API request failed ({exc.code}): {exc.reason}", file=sys.stderr)
            return 1
        except urllib.error.URLError as exc:
            print(f"error: failed to reach GitHub API: {exc.reason}", file=sys.stderr)
            return 1

        tag = str(release.get("tag_name", "")).strip()
        zipball_url = release.get("zipball_url")
        if not zipball_url:
            print(f"error: release {tag!r} missing zipball_url", file=sys.stderr)
            return 1

    if not TAG_RE.match(tag):
        print(f"error: unexpected release tag format: {tag!r}", file=sys.stderr)
        return 1

    display_version = tag if tag.startswith("v") else f"v{tag}"
    print(f"current: {current_version or 'none'}")
    print(f"target:  {display_version}")

    if current_version == display_version and not args.force:
        print(f"ChartMelogne is already at {display_version}.")
        return 0

    if args.dry_run:
        print("dry-run: no files modified.")
        return 0

    with tempfile.TemporaryDirectory(dir=vendor_dir.parent if vendor_dir.parent.exists() else None) as tmp:
        tmp_path = Path(tmp)
        if args.zip_path is not None:
            zip_file = args.zip_path
        else:
            zip_file = tmp_path / f"chartmelogne-{display_version}.zip"
            print(f"downloading {zipball_url} ...")
            try:
                download_file(zipball_url, zip_file)
            except urllib.error.URLError as exc:
                print(f"error: failed to download release zipball: {exc}", file=sys.stderr)
                return 1

        staging_dir = tmp_path / "staging"
        staging_dir.mkdir()
        extract_vendor(zip_file, staging_dir)
        (staging_dir / "VERSION").write_text(f"{display_version}\n", encoding="utf-8")

        replace_dir_atomically(staging_dir, vendor_dir)

    print(f"vendored ChartMelogne {display_version} into {vendor_dir.relative_to(repo_root)}")

    if args.no_commit:
        return 0

    rel_vendor = vendor_dir.relative_to(repo_root).as_posix()
    status = run_git(repo_root, "status", "--porcelain", "--", rel_vendor).stdout.strip()
    if not status:
        print("No changes in vendored files; skipping commit.")
        return 0

    commit_msg = f"chore: update chartmelogne to {display_version}"
    run_git(repo_root, "add", "--all", "--", rel_vendor)
    res = run_git(repo_root, "commit", "-m", commit_msg, "--", rel_vendor, check=False)
    if res.returncode != 0:
        sys.stderr.write(res.stdout)
        sys.stderr.write(res.stderr)
        return res.returncode

    print(f"committed: {commit_msg}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
