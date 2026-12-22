"""Signs a release: writes SHA256SUMS (hash + two spaces + name for every Storely-Setup-*.exe in <dir>) and
SHA256SUMS.sig (base64 Ed25519 signature of SHA256SUMS). Upload both next to the installers.
Key: STORELY_SIGNING_KEY (PEM, for CI) if set, else %USERPROFILE%\\.storely-release\\ed25519_private.pem.
Run: python tools\\sign_release.py dist   (needs: pip install pynacl)"""

from __future__ import annotations

import base64
import hashlib
import re
import sys
from pathlib import Path

from nacl.exceptions import BadSignatureError
from nacl.signing import VerifyKey

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_key import app_public_key, load_private_key, public_b64

REPO = "Ryuu3rs/storely"
NAME_RE = re.compile(r"Storely-Setup-\d+\.\d+\.\d+\.0-(x64|arm64)\.exe")     # same as updater.INSTALLER_RE


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(8 * 1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def publish(tag: str) -> None:
    """Sign a draft GitHub release that CI built: download its installers, sign, upload SUMS + .sig, publish."""
    import subprocess
    import tempfile
    if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        sys.exit("usage: sign_release.py --publish vX.Y.Z")
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run(["gh", "release", "download", tag, "--pattern", "Storely-Setup-*.exe", "--dir", tmp], check=True)
        # only sign what this repo's release workflow built: a tampered draft (or a build from anywhere else) has no
        # matching provenance attestation, and every installed copy would otherwise trust it once signed
        for exe in sorted(Path(tmp).glob("Storely-Setup-*.exe")):
            r = subprocess.run(["gh", "attestation", "verify", str(exe), "--repo", REPO,
                                "--signer-workflow", f"{REPO}/.github/workflows/release.yml"], capture_output=True, text=True)
            if r.returncode != 0:
                sys.exit(f"{exe.name}: no valid build attestation from {REPO}'s release workflow - NOT signing.\n"
                         f"{(r.stderr or r.stdout).strip()[-600:]}")
            print(f"attestation OK: {exe.name}")
        sign(Path(tmp))
        subprocess.run(["gh", "release", "upload", tag, str(Path(tmp) / "SHA256SUMS"), str(Path(tmp) / "SHA256SUMS.sig"),
                        "--clobber"], check=True)
    subprocess.run(["gh", "release", "edit", tag, "--draft=false", "--latest"], check=True)
    print(f"published {tag}")


def main() -> None:
    if len(sys.argv) == 3 and sys.argv[1] == "--publish":
        publish(sys.argv[2])
        return
    if len(sys.argv) != 2 or not Path(sys.argv[1]).is_dir():
        sys.exit("usage: sign_release.py <folder with the Storely-Setup-*.exe installers> | --publish vX.Y.Z")
    sign(Path(sys.argv[1]))


def sign(folder: Path) -> None:
    files = sorted(p for p in folder.glob("Storely-Setup-*.exe") if p.is_file())
    if not files:
        sys.exit(f"no Storely-Setup-*.exe in {folder}")
    bad = [p.name for p in files if not NAME_RE.fullmatch(p.name)]
    if bad:
        sys.exit(f"unexpected installer names (want Storely-Setup-X.Y.Z.0-x64|arm64.exe): {', '.join(bad)}")

    key = load_private_key()
    pub = public_b64(key)
    if pub != app_public_key():
        sys.exit("the signing key doesn't match PUBLIC_KEY in src/updater.rs - installed copies would reject it")
    sums = "".join(f"{sha256(p)}  {p.name}\n" for p in files).encode()
    sig = key.sign(sums).signature
    try:
        VerifyKey(base64.b64decode(pub)).verify(sums, sig)
    except BadSignatureError:
        sys.exit("self-check of the new signature failed")
    (folder / "SHA256SUMS").write_bytes(sums)
    (folder / "SHA256SUMS.sig").write_bytes(base64.b64encode(sig) + b"\n")
    print(sums.decode(), end="")
    print(f"signed {len(files)} installer(s) -> {folder / 'SHA256SUMS'} + SHA256SUMS.sig")


if __name__ == "__main__":
    main()
