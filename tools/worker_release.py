"""Plan, package and publish independent worker archives. Python 3.10+."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import zipfile

# Last shared release containing all 11 archives. Cargo's package version is independent.
BASE = (0, 6, 0)
PLATFORMS = {
    "windows-x64": ("windows-2025", "x86_64-pc-windows-msvc", ("cpu", "amd", "nvidia")),
    "linux-x64": ("ubuntu-22.04", "x86_64-unknown-linux-gnu", ("cpu", "amd", "nvidia")),
    "macos-arm64": ("macos-15", "aarch64-apple-darwin", ("cpu", "metal")),
    "macos-x64": ("macos-15", "x86_64-apple-darwin", ("cpu", "metal")),
    "android-arm64": ("ubuntu-24.04", "aarch64-linux-android", ("cpu",)),
}
FEATURES = {"cpu": "", "amd": "amd-opencl", "nvidia": "nvidia-cuda", "metal": "metal-gpu"}
CHANNELS = [f"{b}-{p}" for p, (_, _, backends) in PLATFORMS.items() for b in backends]
NUMBER = r"(0|[1-9][0-9]*)"


def parse(tag):
    channel, _, version = tag.partition("-v")
    if channel not in CHANNELS or not re.fullmatch(r"\.".join([NUMBER] * 3), version):
        raise ValueError(f"Invalid worker release tag: {tag}")
    return channel, tuple(map(int, version.split(".")))


def build(channel, tag=""):
    backend, platform = channel.split("-", 1)
    system, arch = platform.split("-")
    runner, target, _ = PLATFORMS[platform]
    binary = "mfc-worker" + ("" if backend == "cpu" else f"-{backend}")
    guide = f"{system}-quick-start.md"
    if system == "windows":
        guide = binary.replace("mfc-worker", "windows") + "-quick-start.txt"
    return dict(channel=channel, tag=tag, backend=backend, system=system, arch=arch,
                runner=runner, target=target, binary=binary, feature=FEATURES[backend],
                executable=binary + (".exe" if system == "windows" else ""),
                archive=f"{binary}-{platform}.zip", guide=guide)


def select(tags, published):
    if not tags:
        return [build(channel) for channel in CHANNELS]
    latest = dict.fromkeys(CHANNELS, BASE)
    for previous in published:
        if previous.partition("-v")[0] in CHANNELS:
            channel, version = parse(previous)
            latest[channel] = max(latest[channel], version)
    choices = {}
    for tag in tags:
        channel, version = parse(tag)
        if channel in choices:
            raise ValueError(f"Multiple releases for {channel}")
        if version <= latest[channel]:
            raise ValueError(f"{tag} must be newer than {latest[channel]}")
        choices[channel] = build(channel, tag)
    return list(choices.values())


def output(*cmd):
    return subprocess.check_output(cmd, encoding="utf-8").strip()


def published_tags():
    repo = os.environ["GITHUB_REPOSITORY"]
    return output("gh", "api", "--paginate", f"repos/{repo}/releases?per_page=100",
                  "--jq", ".[] | select(.draft == false) | .tag_name").splitlines()


def annotation(tag):
    parse(tag)
    ref = f"refs/tags/{tag}"
    if output("git", "cat-file", "-t", ref) != "tag":
        raise ValueError(f"{tag} must be annotated")
    if output("git", "rev-parse", f"{ref}^{{commit}}") != output("git", "rev-parse", "HEAD"):
        raise ValueError(f"{tag} points to another commit")
    notes = output("git", "for-each-ref", "--format=%(contents)", ref)
    if not notes:
        raise ValueError(f"Empty release notes for {tag}")
    return notes


def plan():
    event = os.environ["GITHUB_EVENT_NAME"]
    tags = []
    if event == "workflow_dispatch":
        tags = os.environ.get("RELEASE_TAGS", "").replace(",", " ").split()
    elif event == "push" and os.environ["GITHUB_REF"] == "refs/heads/master":
        # Push master and its annotated tags atomically. Only the branch triggers CI.
        tags = [t for t in output("git", "tag", "--points-at", "HEAD").splitlines()
                if t.partition("-v")[0] in CHANNELS]
    if tags and os.environ["GITHUB_REF"] != "refs/heads/master":
        raise ValueError("Release from master only")
    for tag in tags:
        annotation(tag)
    matrix = select(tags, published_tags() if tags else [])
    print("Selected:", ", ".join(item["tag"] or item["channel"] for item in matrix))
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        print("matrix=" + json.dumps({"include": matrix}), file=stream)
        print("publish=" + str(bool(tags)).lower(), file=stream)


def verify(item, directory):
    archive = directory / item["archive"]
    checksum = (directory / (archive.name + ".sha256")).read_text(encoding="ascii")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if checksum.strip() != f"{digest}  {archive.name}":
        raise ValueError(f"Checksum mismatch for {archive}")
    with zipfile.ZipFile(archive) as package:
        if sorted(package.namelist()) != sorted([item["executable"], item["guide"]]):
            raise ValueError(f"Unexpected contents of {archive}")
        expected = "MFChain Worker " + (item["tag"] or "development")
        if expected.encode() not in package.read(item["executable"]) or not package.read(item["guide"]):
            raise ValueError(f"Missing executable version or guide in {archive}")
    print(f"{digest}  {archive.name}")
    return digest


def package(item):
    binary = Path("target", item["target"], "release", item["executable"])
    guide = Path("docs", item["guide"])
    directory = Path("dist")
    directory.mkdir(exist_ok=True)
    archive = directory / item["archive"]
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
        package.write(binary, binary.name)
        package.write(guide, guide.name)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (directory / (archive.name + ".sha256")).write_bytes(f"{digest}  {archive.name}\n".encode())
    verify(item, directory)


def publish(tag):
    channel, _ = parse(tag)
    item = build(channel, tag)
    notes = annotation(tag)
    checksum = verify(item, Path("dist"))
    # Check again after queueing for this channel. Never change a published asset.
    previous = published_tags()
    if tag not in previous:
        select([tag], previous)
        repo = os.environ["GITHUB_REPOSITORY"]
        drafts = output("gh", "api", "--paginate", f"repos/{repo}/releases?per_page=100",
                        "--jq", ".[] | select(.draft == true) | .tag_name").splitlines()
        title = "MFChain Worker " + tag
        if tag not in drafts:
            subprocess.run(["gh", "release", "create", tag, "--verify-tag", "--draft",
                            "--title", title, "--notes-file", "-"], input=notes, encoding="utf-8", check=True)
        else:
            draft = json.loads(output("gh", "release", "view", tag, "--json", "name,isDraft,body"))
            if not draft["isDraft"] or draft["name"] != title or draft["body"].strip() != notes:
                raise ValueError(f"Unexpected draft for {tag}")
        archive = str(Path("dist", item["archive"]))
        subprocess.run(["gh", "release", "upload", tag, archive, archive + ".sha256", "--clobber"], check=True)
        with tempfile.TemporaryDirectory() as temp:
            subprocess.run(["gh", "release", "download", tag, "--dir", temp], check=True)
            if verify(item, Path(temp)) != checksum:
                raise ValueError("Uploaded files differ from the build")
        subprocess.run(["gh", "release", "edit", tag, "--draft=false", "--latest=false"], check=True)
    with tempfile.TemporaryDirectory() as temp:
        subprocess.run(["gh", "release", "download", tag, "--dir", temp], check=True)
        verify(item, Path(temp))


if __name__ == "__main__":
    if sys.argv[1:] == ["plan"]:
        plan()
    elif sys.argv[1:] == ["package"]:
        package(build(os.environ["CHANNEL"], os.environ.get("MFC_WORKER_TAG", "")))
    elif sys.argv[1:] == ["publish"]:
        publish(os.environ["MFC_WORKER_TAG"])
    else:
        raise SystemExit("Expected plan, package or publish")
