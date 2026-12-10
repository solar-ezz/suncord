import argparse
import json
import time
import urllib.error
import urllib.request
import zlib


def download(url):
    for attempt in range(6):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                return response.read()
        except (urllib.error.URLError, TimeoutError):
            if attempt == 5:
                raise
            time.sleep(5)


def verify(url, crc, prefix, marker=b""):
    contents = download(url)
    if not contents.startswith(prefix) or marker not in contents:
        raise ValueError(f"{url} is not the advertised installer or loader")
    if zlib.crc32(contents) != crc:
        raise ValueError(f"{url} does not match the release CRC-32")
    print(f"Verified {url} ({len(contents):,} bytes)", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("site")
    parser.add_argument("repository")
    args = parser.parse_args()
    site = args.site.rstrip("/")
    releases = f"https://github.com/{args.repository}/releases/latest/download"
    manifest = json.loads(download(f"{site}/version.json"))
    marker = f"phoenix-version:{manifest['loader']};".encode()

    for os_name in ("linux", "macos"):
        script = f"suncord-{os_name}.sh"
        verify(f"{site}/plugins/{script}", manifest["launcher_crcs"][script], b"#!/bin/sh")

    for arch in ("x86_64", "aarch64"):
        launcher = f"suncord-windows-{arch}.exe"
        verify(f"{releases}/{launcher}", manifest["launcher_crcs"][launcher], b"MZ")
        for loader, prefix in (
            (f"phoenix-windows-{arch}.dll", b"MZ"),
            (f"libphoenix-linux-{arch}.so", b"\x7fELF"),
        ):
            verify(f"{site}/plugins/{loader}", manifest["loader_crcs"][loader], prefix, marker)

    for arch in ("arm64", "x86_64"):
        loader = f"libphoenix-macos-{arch}.dylib"
        verify(f"{site}/plugins/{loader}", manifest["loader_crcs"][loader], b"\xcf\xfa\xed\xfe", marker)


if __name__ == "__main__":
    main()
