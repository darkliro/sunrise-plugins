#!/usr/bin/env python3
"""Validate catalog.json and build/distribute Sunrise .smod plugin artifacts.

Usage:
  tools/release_catalog.py --validate
  tools/release_catalog.py --dry-run
  tools/release_catalog.py --pack all --out-dir dist --dry-run
  tools/release_catalog.py --pack sunrise-chunkloaders --out-dir dist [--update-catalog]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python < 3.11
    tomllib = None

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CATALOG = ROOT / "catalog.json"
DEFAULT_BIN = "/home/arthur/.cargo/bin/sunrise-plugin"

EXPECTED_SCHEMA = 1
EXPECTED_SDK = "8.2.0"
EXPECTED_SDK_VERSION = "v8.2.0"
EXPECTED_BRIDGE = "0.9.3"
EXPECTED_API = "0.2"
EXPECTED_PLUGIN_COUNT = 43
EXPECTED_SDK_TAG = "v8.2.0"

REQUIRED_FIELDS = (
    "id",
    "name",
    "category",
    "description",
    "repo",
    "version",
    "api",
    "license",
    "tag",
    "release_url",
    "smod_url",
    "sha256",
    "sdk_tag",
)
URL_FIELDS = ("repo", "release_url", "smod_url")
ID_RE = re.compile(r"^sunrise-[a-z0-9]+(?:-[a-z0-9]+)*$")
VERSION_RE = re.compile(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
SUSPICIOUS_PATTERNS = (
    "..",
    "\\",
    "\x00",
    "file://",
    "ssh://",
    "git@",
    "/tmp/",
    "/run/media/",
    "/home/",
    "${",
)


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def load_catalog(path: Path) -> dict:
    try:
        with path.open(encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, json.JSONDecodeError) as exc:
        fail(f"cannot read catalog {path}: {exc}")
    if not isinstance(data, dict):
        fail("catalog root must be a JSON object")
    return data


def iter_strings(value, prefix=""):
    if isinstance(value, str):
        yield prefix, value
    elif isinstance(value, dict):
        for key, item in value.items():
            yield from iter_strings(item, f"{prefix}.{key}" if prefix else str(key))
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from iter_strings(item, f"{prefix}[{index}]")


def validate_catalog(data: dict) -> list[str]:
    errors: list[str] = []

    if data.get("schema_version") != EXPECTED_SCHEMA:
        errors.append(f"schema_version must be {EXPECTED_SCHEMA}")
    if data.get("sdk") != EXPECTED_SDK:
        errors.append(f"sdk must be {EXPECTED_SDK}")
    if data.get("sdk_version") != EXPECTED_SDK_VERSION:
        errors.append(f"sdk_version must be {EXPECTED_SDK_VERSION}")
    if data.get("bridge") != EXPECTED_BRIDGE:
        errors.append(f"bridge must be {EXPECTED_BRIDGE}")
    if data.get("api_version") != EXPECTED_API:
        errors.append(f"api_version must be {EXPECTED_API}")

    plugins = data.get("plugins")
    if not isinstance(plugins, list):
        return errors + ["plugins must be an array"]
    if len(plugins) != EXPECTED_PLUGIN_COUNT:
        errors.append(f"plugins must contain exactly {EXPECTED_PLUGIN_COUNT} entries (got {len(plugins)})")

    seen_ids: set[str] = set()
    for index, plugin in enumerate(plugins):
        label = f"plugins[{index}]"
        if not isinstance(plugin, dict):
            errors.append(f"{label} must be an object")
            continue

        plugin_id = plugin.get("id")
        if isinstance(plugin_id, str):
            label = f"plugins[{index}]({plugin_id})"
        else:
            errors.append(f"{label}.id must be a non-empty string")

        for field in REQUIRED_FIELDS:
            value = plugin.get(field)
            if not isinstance(value, str) or not value.strip():
                errors.append(f"{label}.{field} must be a non-empty string")

        if not isinstance(plugin_id, str):
            continue

        if not ID_RE.fullmatch(plugin_id):
            errors.append(f"{label}.id has an invalid format: {plugin_id!r}")
        if plugin_id in seen_ids:
            errors.append(f"{label}.id is duplicated: {plugin_id}")
        seen_ids.add(plugin_id)

        version = plugin.get("version")
        tag = plugin.get("tag")
        if isinstance(version, str):
            if not VERSION_RE.fullmatch(version):
                errors.append(f"{label}.version has an invalid format: {version!r}")
            if isinstance(tag, str) and tag != f"v{version}":
                errors.append(f"{label}.tag must be 'v{version}' (got {tag!r})")

        if plugin.get("sdk_tag") != EXPECTED_SDK_TAG:
            errors.append(f"{label}.sdk_tag must be {EXPECTED_SDK_TAG} (got {plugin.get('sdk_tag')!r})")
        if plugin.get("api") != EXPECTED_API:
            errors.append(f"{label}.api must be {EXPECTED_API} (got {plugin.get('api')!r})")

        sha = plugin.get("sha256")
        if isinstance(sha, str) and not SHA256_RE.fullmatch(sha):
            errors.append(f"{label}.sha256 must be 64 lowercase hex characters")

        repo = plugin.get("repo")
        release_url = plugin.get("release_url")
        smod_url = plugin.get("smod_url")
        for field in URL_FIELDS:
            url = plugin.get(field)
            if not isinstance(url, str):
                continue
            if not url.startswith("https://github.com/"):
                errors.append(f"{label}.{field} must be an https://github.com/ URL")
            if any(ch.isspace() for ch in url):
                errors.append(f"{label}.{field} must not contain whitespace")
            if any(pattern in url for pattern in SUSPICIOUS_PATTERNS):
                errors.append(f"{label}.{field} contains a suspicious path/URL fragment")

        if isinstance(repo, str) and repo.endswith("/"):
            errors.append(f"{label}.repo must not end with '/'")
        if isinstance(repo, str) and isinstance(tag, str) and isinstance(release_url, str):
            expected_release = f"{repo}/releases/tag/{tag}"
            if release_url != expected_release:
                errors.append(f"{label}.release_url must be {expected_release}")
        if (
            isinstance(repo, str)
            and isinstance(tag, str)
            and isinstance(smod_url, str)
            and not smod_url.startswith(f"{repo}/releases/download/{tag}/")
        ):
            errors.append(f"{label}.smod_url must point to a release asset under {repo}/releases/download/{tag}/")
        if isinstance(smod_url, str) and not smod_url.endswith(".smod"):
            errors.append(f"{label}.smod_url must end with .smod")

        # Any string in the entry must be free of local/escaping path fragments.
        for path, text in iter_strings(plugin, label):
            if path.endswith(("repo", "release_url", "smod_url")):
                continue
            if any(pattern in text for pattern in SUSPICIOUS_PATTERNS):
                errors.append(f"{path} contains a suspicious path fragment")

    return errors


def command_validate(catalog_path: Path, data: dict) -> None:
    errors = validate_catalog(data)
    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        fail(f"catalog validation failed with {len(errors)} error(s)")
    local = [p["id"] for p in data["plugins"] if (ROOT / p["id"]).is_dir()]
    print(
        f"catalog ok: {len(data['plugins'])} plugins, sdk {EXPECTED_SDK}, "
        f"sdk_tag {EXPECTED_SDK_TAG}, bridge {EXPECTED_BRIDGE}, api {EXPECTED_API}"
    )
    print(f"local plugin directories: {len(local)}")
    return local


def resolve_plugin_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    if os.path.isfile(DEFAULT_BIN) and os.access(DEFAULT_BIN, os.X_OK):
        return DEFAULT_BIN
    found = shutil.which("sunrise-plugin")
    if found:
        return found
    fail(f"sunrise-plugin not found (tried {DEFAULT_BIN} and PATH)")
    return DEFAULT_BIN  # unreachable


def read_manifest(plugin_dir: Path) -> dict:
    manifest = plugin_dir / "sunrise-mod.toml"
    if not manifest.is_file():
        fail(f"missing manifest: {manifest}")
    if tomllib is not None:
        try:
            with manifest.open("rb") as f:
                return tomllib.load(f)
        except (OSError, tomllib.TOMLDecodeError) as exc:
            fail(f"cannot parse {manifest}: {exc}")
    text = manifest.read_text(encoding="utf-8")
    parsed = {}
    for key in ("id", "name", "version", "license", "api"):
        match = re.search(rf'^{key}\s*=\s*"([^"]*)"', text, re.MULTILINE)
        if match:
            parsed[key] = match.group(1)
    return parsed


def select_plugins(data: dict, target: str, out_dir: Path) -> list[dict]:
    if target == "all":
        selected = [p for p in data["plugins"] if (ROOT / p["id"]).is_dir()]
        if not selected:
            fail("no local plugin directories found")
        return selected
    matches = [p for p in data["plugins"] if p["id"] == target]
    if not matches:
        fail(f"plugin not found in catalog: {target}")
    plugin = matches[0]
    if not (ROOT / plugin["id"]).is_dir():
        fail(f"plugin {target} is catalogued but has no local directory in this monorepo")
    return [plugin]


def run_command(args: list[str], cwd: Path, env: dict, dry_run: bool) -> None:
    display = " ".join(args)
    if dry_run:
        print(f"[dry-run] (cd {cwd}) {display}")
        return
    print(f"+ {display}", flush=True)
    result = subprocess.run(args, cwd=cwd, env=env, check=False)
    if result.returncode != 0:
        fail(f"command failed ({result.returncode}): {display}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def asset_name(plugin: dict, version: str) -> str:
    repo = plugin.get("repo", "")
    existing = plugin.get("smod_url", "")
    if repo.rstrip("/").endswith("/sunrise-plugins"):
        return f"{plugin['id']}-v{version}.smod"
    if f"-v{plugin.get('version', '')}.smod" in existing.rsplit("/", 1)[-1]:
        return f"{plugin['id']}-v{version}.smod"
    return f"{plugin['id']}.smod"


def write_catalog_atomic(path: Path, data: dict) -> None:
    fd, tmp_name = tempfile.mkstemp(prefix=f"{path.name}.", suffix=".tmp", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2, ensure_ascii=False)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, path)
        dir_fd = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)
    except BaseException:
        try:
            tmp_path.unlink()
        except OSError:
            pass
        raise


def pack_plugins(
    data: dict,
    catalog_path: Path,
    plugin_bin: str,
    target: str,
    out_dir: Path,
    update_catalog: bool,
    dry_run: bool,
) -> None:
    selected = select_plugins(data, target, out_dir)
    env = os.environ.copy()
    env["CARGO_BUILD_JOBS"] = "2"
    if not dry_run:
        out_dir.mkdir(parents=True, exist_ok=True)
    modified = False

    for plugin in selected:
        plugin_id = plugin["id"]
        plugin_dir = ROOT / plugin_id
        manifest = read_manifest(plugin_dir)
        manifest_id = str(manifest.get("id", "")).replace("_", "-")
        if manifest_id != plugin_id:
            fail(f"{plugin_id}: manifest id {manifest.get('id')!r} does not match catalog id")
        manifest_version = str(manifest.get("version", ""))
        if manifest_version != plugin["version"]:
            fail(
                f"{plugin_id}: manifest version {manifest_version!r} does not match "
                f"catalog version {plugin['version']!r} (update catalog.json first)"
            )
        manifest_api = str(manifest.get("api", ""))
        if manifest_api != plugin["api"]:
            fail(f"{plugin_id}: manifest api {manifest_api!r} does not match catalog api {plugin['api']!r}")

        out_file = out_dir / asset_name(plugin, manifest_version)
        run_command([plugin_bin, "check", str(plugin_dir)], ROOT, env, dry_run)
        run_command(
            [plugin_bin, "pack", str(plugin_dir), str(out_file), "--release", "--locked"],
            ROOT,
            env,
            dry_run,
        )
        run_command([plugin_bin, "verify", str(plugin_dir)], ROOT, env, dry_run)
        if dry_run:
            print(f"[dry-run] sha256sum {out_file}")
            continue

        if not out_file.is_file():
            fail(f"pack did not produce {out_file}")
        digest = sha256_file(out_file)
        print(f"sha256 {digest}  {out_file}")

        if update_catalog:
            tag = f"v{manifest_version}"
            repo = plugin["repo"]
            plugin["tag"] = tag
            plugin["release_url"] = f"{repo}/releases/tag/{tag}"
            plugin["smod_url"] = f"{repo}/releases/download/{tag}/{out_file.name}"
            plugin["sha256"] = digest
            plugin["sdk_tag"] = EXPECTED_SDK_TAG
            modified = True

    if update_catalog:
        if dry_run:
            print(f"[dry-run] atomically update {catalog_path}")
        elif modified:
            errors = validate_catalog(data)
            if errors:
                for error in errors:
                    print(f"error: {error}", file=sys.stderr)
                fail("refusing to write invalid catalog")
            write_catalog_atomic(catalog_path, data)
            print(f"updated {catalog_path} atomically")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--catalog", type=Path, default=DEFAULT_CATALOG, help="path to catalog.json")
    parser.add_argument("--validate", action="store_true", help="validate catalog.json and exit")
    parser.add_argument("--dry-run", action="store_true", help="validate and print planned actions without building")
    parser.add_argument("--pack", metavar="PLUGIN|all", help="pack a plugin id (or all local plugins)")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist", help="output directory for .smod files")
    parser.add_argument(
        "--update-catalog",
        action="store_true",
        help="atomically update sha256/URL metadata in catalog.json after packing",
    )
    parser.add_argument("--plugin-bin", default=None, help="path to sunrise-plugin binary")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    catalog_path = args.catalog.resolve()
    data = load_catalog(catalog_path)
    local = command_validate(catalog_path, data)

    if args.pack:
        plugin_bin = resolve_plugin_bin(args.plugin_bin)
        out_dir = args.out_dir if args.out_dir.is_absolute() else (ROOT / args.out_dir)
        if args.dry_run:
            selected = select_plugins(data, args.pack, out_dir)
            print(f"dry-run: would pack {len(selected)} plugin(s) into {out_dir}")
            print(f"dry-run: plugin binary {plugin_bin} (CARGO_BUILD_JOBS=2)")
        pack_plugins(
            data,
            catalog_path,
            plugin_bin,
            args.pack,
            out_dir,
            args.update_catalog,
            args.dry_run,
        )
    elif args.validate or args.dry_run:
        if args.dry_run:
            print(f"dry-run: catalog valid; {len(local)} local plugin(s) packable into {args.out_dir}")
            print("dry-run: no build or file mutation performed")
    else:
        print("validation complete (use --pack <plugin|all> --out-dir <dir> to build)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
