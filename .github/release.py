"""Prepare the CI draft or verify and sign it locally. No signing key in CI."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
# Preserve the artifact boundaries when downloading on both CI and the Mac.
ARTIFACTS = {
    "BetterDrive-windows-x64-setup": "windows-x64-setup.exe",
    "BetterDrive-windows-arm64-setup": "windows-arm64-setup.exe",
    "BetterDrive-linux-archive": "linux-x86_64.tar.gz",
    "BetterDrive-linux-deb": "linux-amd64.deb",
}


def require(ok, message):
    if not ok:
        raise SystemExit(f"Release refused: {message}")


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def api(repo, path, *args):
    return json.loads(output("gh", "api", f"repos/{repo}/{path}", *args))


def digest(path):
    require(not path.is_symlink() and path.is_file() and path.stat().st_size > 0,
            f"missing or invalid file {path.name}")
    sha = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            sha.update(chunk)
    return "sha256:" + sha.hexdigest()


def assets(directory, version):
    require(set(p.name for p in directory.iterdir()) == set(ARTIFACTS), "unexpected CI artifacts")
    result = {}
    for artifact, suffix in ARTIFACTS.items():
        folder = directory / artifact
        file = folder / f"BetterDrive-{version}-{suffix}"
        require(not folder.is_symlink() and list(folder.iterdir()) == [file], f"invalid {artifact}")
        result[file] = digest(file)
    return result


def release_id(repo, tag):
    ids = output("gh", "api", f"repos/{repo}/releases?per_page=100", "--paginate",
                 "--jq", f'.[] | select(.tag_name == "{tag}") | .id')
    require(not ids or ids.isdecimal(), f"multiple releases for {tag}")
    return ids


def release_assets(release):
    remote = {a["name"]: a["digest"] for a in release["assets"] if a["state"] == "uploaded"}
    require(len(remote) == len(release["assets"]), "duplicate or incomplete release files")
    return remote


def draft_assets(repo, tag, rid):
    require(rid, f"no CI draft for {tag}")
    release = api(repo, f"releases/{rid}")
    require(release["tag_name"] == tag and release["draft"] and not release["prerelease"],
            f"{tag} is not the expected draft")
    return release_assets(release)


def require_immutability(repo):
    require(api(repo, "immutable-releases").get("enabled") is True,
            "enable release immutability before publishing")


def names(files):
    return {path.name: sha for path, sha in files.items()}


def prepare(repo, tag, sha, directory):
    files = assets(directory, tag[1:])
    rid = release_id(repo, tag)
    if not rid:
        notes = output("sh", ".github/release-notes.sh", tag[1:])
        subprocess.run(["gh", "release", "create", tag, "--repo", repo, "--draft", "--verify-tag",
                        "--target", sha, "--title", f"BetterDrive {tag[1:]}", "--notes-file", "-"],
                       input=notes, text=True, check=True)
        rid = release_id(repo, tag)
    # Resume a partial upload only if every existing file still matches this run.
    existing = draft_assets(repo, tag, rid)
    require(existing.items() <= names(files).items(), "draft contains unexpected or changed assets")
    missing = [file for file in files if file.name not in existing]
    if missing:
        subprocess.run(["gh", "release", "upload", tag, "--repo", repo, *missing], check=True)
    require(draft_assets(repo, tag, rid) == names(files), "incomplete CI upload")


def approved_run(repo, tag, sha):
    require(not os.environ.get("GITHUB_ACTIONS"), "publish only from the signing Mac")
    require(os.environ.get("CONFIRM_UPDATE_COMMIT") == sha, "confirm the full reviewed commit SHA")
    require_immutability(repo)
    require(not output("git", "status", "--porcelain"), "the signing checkout must be clean")
    require(output("git", "rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}") == sha,
            "local tag differs from the reviewed commit")
    main = api(repo, "branches/main")["commit"]["sha"]
    require(api(repo, f"compare/{sha}...{main}")["merge_base_commit"]["sha"] == sha,
            "release commit is outside main")
    path = f"actions/workflows/ci.yml/runs?event=push&branch={tag}&head_sha={sha}&per_page=1"
    runs = api(repo, path)["workflow_runs"]
    require(runs and runs[0]["head_sha"] == sha and runs[0]["head_branch"] == tag
            and runs[0]["event"] == "push" and runs[0]["conclusion"] == "success",
            f"no successful CI run for {tag} at {sha}")
    run_id = str(runs[0]["id"])
    jobs = api(repo, f"actions/runs/{run_id}/jobs?per_page=100")["jobs"]
    # A branch with the tag's name skips 'release'. Never accept its builds.
    require(any(j["name"] == "release" and j["conclusion"] == "success" for j in jobs),
            "CI did not complete the release job")
    return run_id


def publish(repo, tag, sha, mac_files):
    mac = f"BetterDrive-{tag[1:]}-macos-universal"
    expected = [mac + ".dmg", "appcast.xml"]
    require([file.name for file in mac_files] in (expected, expected + [mac + ".pkg"]),
            "expected the signed Mac disk image, Sparkle feed and optional installer")
    run_id = approved_run(repo, tag, sha)
    rid = release_id(repo, tag)
    draft_assets(repo, tag, rid)
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp).resolve()
        selectors = [arg for artifact in ARTIFACTS for arg in ("--name", artifact)]
        subprocess.run(["gh", "run", "download", run_id, "--repo", repo, "--dir", folder,
                        *selectors], check=True)
        files = assets(folder, tag[1:])
        require(draft_assets(repo, tag, rid) == names(files), "draft differs from CI artifacts")
        extra = {path: digest(path) for path in mac_files}
        base = f"https://github.com/{repo}/releases"
        manifest = folder / "latest.json"
        body = {"version": tag[1:], "page": f"{base}/tag/{tag}", "assets": [
            {"name": file.name, "url": f"{base}/download/{tag}/{file.name}", "digest": sha256}
            for file, sha256 in files.items()
        ]}
        manifest.write_text(json.dumps(body, indent=2) + "\n", encoding="utf-8")
        extra[manifest] = digest(manifest)
        subprocess.run([ROOT / "mac/sign-update.sh", manifest], cwd=ROOT, check=True)
        signature = folder / "latest.json.sig"
        extra[signature] = digest(signature)
        # Use the same verifier as installed clients before uploading anything.
        subprocess.run(["cargo", "run", "--locked", "-p", "bd-ffi", "--example", "verify-update",
                        "--", manifest, signature, *files], cwd=ROOT, check=True)
        require(digest(manifest) == extra[manifest], "manifest changed during signing")
        require(draft_assets(repo, tag, rid) == names(files), "draft changed during signing")
        subprocess.run(["gh", "release", "upload", tag, "--repo", repo, *extra], check=True)
        require(api(repo, f"commits/refs/tags/{tag}")["sha"] == sha, "release tag changed")
        expected_assets = names({**files, **extra})
        require_immutability(repo)
        require(draft_assets(repo, tag, rid) == expected_assets, "final file mismatch")
        # Use the verified draft ID, even if a different release appears for this tag.
        published = api(repo, f"releases/{rid}", "--method", "PATCH",
                        "-F", "draft=false", "-f", "make_latest=true")
        if (published["draft"] or published["tag_name"] != tag
                or not published.get("immutable") or release_assets(published) != expected_assets):
            raise SystemExit(f"WARNING: {tag} may be public. Inspect its files and immutability immediately.")


def main(action, repo, version, *paths):
    os.environ.update(GH_HOST="github.com", GH_PROMPT_DISABLED="1")
    require(re.fullmatch(r"[a-zA-Z0-9._-]+/[a-zA-Z0-9._-]+", repo), "invalid repository")
    if action != "draft":
        require(repo.lower() == "keytrap-x86/betterdrive", "unexpected Windows/Linux update repository")
    require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version), "invalid version")
    tag = f"v{version}"
    sha = output("git", "rev-parse", "HEAD")
    require(api(repo, f"commits/refs/tags/{tag}")["sha"] == sha, "remote tag differs from local HEAD")
    workspace = json.loads(output("cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"))
    require(any(p["name"] == "bd-app" and p["version"] == version for p in workspace["packages"]),
            "tag does not match the application version")
    if action == "draft":
        require(os.environ.get("GITHUB_SHA") == sha and os.environ.get("GITHUB_REF") == f"refs/tags/{tag}",
                "draft requires the tag's CI checkout")
        prepare(repo, tag, sha, Path(paths[0]))
    elif action == "preflight":
        approved_run(repo, tag, sha)
        draft_assets(repo, tag, release_id(repo, tag))
    elif action == "publish":
        require(os.environ.get("PUBLISH") == "1", "set PUBLISH=1")
        publish(repo, tag, sha, [Path(p) for p in paths])
    else:
        raise SystemExit("Expected draft, preflight or publish")


if __name__ == "__main__":
    main(*sys.argv[1:])
