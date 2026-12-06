"""Sign a packaged Darwin executable and attest the final bytes."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import tempfile
import uuid


def run(*args, timeout=120):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=timeout)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require(condition, detail):
    if not condition:
        raise SystemExit(detail)


def security_stdin(*words):
    # security -i accepts arguments through stdin. The CI export password is hex.
    require(all(not re.search(r'["\\\x00-\x1f]', word) for word in words),
            "Unsupported characters in keychain arguments")
    command = " ".join(f'"{word}"' for word in words)
    result = subprocess.run(
        ("/usr/bin/security", "-i"), input=command + "\n",
        capture_output=True, text=True, timeout=120,
    )
    require(result.returncode == 0 and not result.stderr,
            f"Keychain operation failed: {words[0]}")


def notary_args(profile, directory, encoded_key):
    if profile:
        return ("--keychain-profile", profile)
    key = directory / "AuthKey.p8"
    key.write_bytes(base64.b64decode(encoded_key, validate=True))
    key_id = os.environ["APPLE_NOTARY_KEY_ID"]
    issuer = os.environ.get("APPLE_NOTARY_ISSUER_ID", "")
    kind = os.environ["APPLE_NOTARY_KEY_KIND"]
    require(re.fullmatch(r"[A-Za-z0-9]{10,}", key_id), "Invalid Apple Notary Key ID")
    if kind == "team":
        require(re.fullmatch(r"[0-9a-fA-F-]{36}", issuer) and str(uuid.UUID(issuer)) == issuer.lower(),
                "Invalid Apple Notary issuer ID")
        return ("--key", str(key), "--key-id", key_id, "--issuer", issuer)
    require(kind == "individual" and not issuer, "Invalid Apple Notary key kind or issuer")
    return ("--key", str(key), "--key-id", key_id)


def sign(binary, identity, profile, directory, encoded_certificate, password):
    keychain = directory / "signing.keychain-db"
    selector = identity
    original_search = None
    try:
        if not profile:
            original_search = shlex.split(
                run("/usr/bin/security", "list-keychains", "-d", "user").stdout)
            keychain_password = secrets.token_hex(32)
            require(re.fullmatch(r"[A-Za-z0-9_-]{24,128}", password), "Invalid CI export password")
            certificate = directory / "signing.p12"
            certificate.write_bytes(base64.b64decode(
                encoded_certificate, validate=True))
            security_stdin("create-keychain", "-p", keychain_password, str(keychain))
            security_stdin("set-keychain-settings", "-lut", "600", str(keychain))
            security_stdin("unlock-keychain", "-p", keychain_password, str(keychain))
            # A PKCS#12 export may contain only the leaf and private key.
            issuer = directory / "DeveloperIDG2CA.cer"
            run("/usr/bin/curl", "--fail", "--silent", "--show-error", "--proto", "=https",
                "--output", str(issuer),
                "https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer")
            require(sha256(issuer) == "f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a",
                    "Apple Developer ID G2 intermediate fingerprint mismatch")
            run("/usr/bin/security", "add-certificates", "-k", str(keychain), str(issuer))
            security_stdin("import", str(certificate), "-k", str(keychain),
                           "-P", password, "-T", "/usr/bin/codesign")
            security_stdin("set-key-partition-list", "-S", "apple-tool:,apple:,codesign:",
                           "-s", "-k", keychain_password, str(keychain))
            identities = run("/usr/bin/security", "find-identity", "-v", "-p", "codesigning",
                             str(keychain)).stdout
            matching = re.findall(r'(?m)^\s*\d+\) ([A-Fa-f0-9]{40}) "' +
                                  re.escape(identity) + r'"\s*$', identities)
            require(len(matching) == 1,
                    "The temporary keychain has no unique trusted Developer ID identity")
            selector = matching[0]
            run("/usr/bin/security", "list-keychains", "-d", "user", "-s", str(keychain))
        binary.chmod(0o700)
        try:
            run("/usr/bin/codesign", "--force", "--options", "runtime", "--timestamp",
                "--identifier", "dev.open-compute.ocd", "--sign", selector, str(binary))
        except subprocess.CalledProcessError as error:
            raise SystemExit(f"codesign: {error.stderr.strip()}") from None
    finally:
        if keychain.exists():
            try:
                run("/usr/bin/security", "delete-keychain", str(keychain))
            finally:
                if original_search is not None:
                    run("/usr/bin/security", "list-keychains", "-d", "user", "-s", *original_search)


def notarize(binary, report_path, args, directory):
    archive = directory / "ocd.zip"
    run("/usr/bin/ditto", "-c", "-k", "--keepParent", str(binary), str(archive))
    result = json.loads(run("xcrun", "notarytool", "submit", str(archive), *args,
                            "--output-format", "json", timeout=600).stdout)
    submission = str(uuid.UUID(result["id"]))
    report_path.with_name("notary-submission-id.txt").write_text(submission + "\n")
    print(f"Apple Notary submission {submission}", flush=True)
    result = json.loads(run("xcrun", "notarytool", "wait", submission, *args,
                            "--timeout", "30m", "--output-format", "json", timeout=1890).stdout)
    require(result.get("id") == submission, "Apple returned an unexpected submission ID")
    if result.get("status") != "Accepted":
        if result.get("status") == "Invalid":
            log = json.loads(run("xcrun", "notarytool", "log", submission, *args).stdout)
            for issue in log.get("issues") or []:
                print(f"Notary issue: {issue.get('path')} — {issue.get('message')}", flush=True)
        raise SystemExit(f"Apple did not accept submission {submission}")
    return submission


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("package_report", type=Path)
    parser.add_argument("signing_report", type=Path)
    parser.add_argument("--keychain-profile")
    args = parser.parse_args()
    encoded_key = os.environ.pop("APPLE_NOTARY_API_KEY_P8_BASE64", "")
    encoded_certificate = os.environ.pop("APPLE_SIGNING_CERTIFICATE_P12_BASE64", "")
    password = os.environ.pop("APPLE_SIGNING_CERTIFICATE_PASSWORD", "")
    require(args.keychain_profile or (encoded_key and encoded_certificate and password),
            "The CI signing and notarization credentials are incomplete")
    binary = args.binary.resolve(strict=True)
    report = json.loads(args.package_report.read_text())
    require(report.get("schemaVersion") == 1 and report.get("target") == "darwin-arm64"
            and report.get("revision") == run("git", "rev-parse", "HEAD").stdout.strip()
            and report.get("bytes") == binary.stat().st_size
            and report.get("sha256") == sha256(binary), "Package report does not match candidate")
    require(run("/usr/bin/lipo", "-archs", str(binary)).stdout.strip() == "arm64",
            "Expected a Darwin ARM64 executable")

    identity = os.environ["APPLE_SIGNING_IDENTITY"]
    team = os.environ["APPLE_DEVELOPER_TEAM_ID"]
    fingerprint = os.environ["APPLE_SIGNING_CERTIFICATE_SHA256"].lower()
    require(re.fullmatch(r"[A-Z0-9]{10}", team)
            and identity.startswith("Developer ID Application: ")
            and identity.endswith(f" ({team})")
            and re.fullmatch(r"[a-f0-9]{64}", fingerprint), "Invalid signing identity configuration")

    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="oc-macos-signing-", dir=os.getenv("RUNNER_TEMP")) as temporary:
        directory = Path(temporary)
        auth = notary_args(args.keychain_profile, directory, encoded_key)
        sign(binary, identity, args.keychain_profile, directory, encoded_certificate, password)
        run("/usr/bin/codesign", "--verify", "--strict", "--verbose=4", str(binary))
        prefix = directory / "certificate"
        signed = run("/usr/bin/codesign", "-dv", "--verbose=4",
                     f"--extract-certificates={prefix}", str(binary)).stderr
        require(sha256(Path(str(prefix) + "0")) == fingerprint, "Signed with unexpected certificate")
        lines = signed.splitlines()
        require(f"Authority={identity}" in lines and f"TeamIdentifier={team}" in lines
                and re.search(r"(?m)^CodeDirectory .*flags=0x[0-9a-f]+\(runtime\)", signed)
                and re.search(r"(?m)^Timestamp=.+$", signed), "Unexpected code signature")
        cdhash = re.search(r"(?m)^CDHash=([a-f0-9]{40})$", signed)
        require(cdhash, "Missing code directory digest")
        signed_hash = sha256(binary)
        submission = notarize(binary, args.signing_report, auth, directory)
        run("/usr/bin/codesign", "--verify", "--strict", "--verbose=4",
            "--check-notarization", "-R=notarized", str(binary))
        require(sha256(binary) == signed_hash, "Signed binary changed during qualification")
        report.update(destination=binary.name, bytes=binary.stat().st_size, sha256=signed_hash,
                      appleSigning={"teamId": team, "certificateSha256": fingerprint,
                                    "cdhash": cdhash.group(1), "hardenedRuntime": True,
                                    "secureTimestamp": True, "notarizationStatus": "Accepted",
                                    "notarizationSubmissionId": submission})
        args.signing_report.write_text(json.dumps(report, indent=2) + "\n")
        print("Apple accepted the submission and macOS verified the notarization requirement.", flush=True)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        raise SystemExit(f"{Path(error.cmd[0]).name} failed with exit status {error.returncode}") from None
    except subprocess.TimeoutExpired as error:
        raise SystemExit(f"{Path(error.cmd[0]).name} timed out") from None
