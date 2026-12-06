#!/usr/bin/env python3
"""把 work/importer-v2 编译成「单文件双击运行」的桌面程序（Rust + tao/wry）。

产物形态：
  Windows  SteamCollectionImporter.exe          —— 一个文件，没有 Resources 目录
  macOS    SteamCollectionImporter.app/Contents/MacOS/SteamCollectionImporter
                                               —— .app 里只有这一个可执行文件
"""

import argparse
import os
import platform as py_platform
import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CORE = ROOT / "work/importer-v2"
CRATE_BIN = "steam-collection-importer"
APP_NAME = "SteamCollectionImporter"
BUNDLE_ID = "cn.alexzhong.steam-collection-organizer"

TARGET_MAP = {
    "windows/amd64": "x86_64-pc-windows-msvc",
    "windows/arm64": "aarch64-pc-windows-msvc",
    "darwin/arm64": "aarch64-apple-darwin",
    "darwin/amd64": "x86_64-apple-darwin",
    "linux/amd64": "x86_64-unknown-linux-gnu",
}

INFO_PLIST = {
    "CFBundleExecutable": APP_NAME,
    "CFBundleIdentifier": BUNDLE_ID,
    "CFBundleName": "Steam 收藏整理",
    "CFBundleDisplayName": "Steam 收藏整理",
    "CFBundlePackageType": "APPL",
    "CFBundleIconFile": "AppIcon",
    "CFBundleInfoDictionaryVersion": "6.0",
    "LSMinimumSystemVersion": "11.0",
    "NSHighResolutionCapable": True,
    "NSPrincipalClass": "NSApplication",
}


def find_cargo() -> str:
    found = shutil.which("cargo")
    if found:
        return found
    suffix = ".exe" if os.name == "nt" else ""
    fallback = Path.home() / ".cargo" / "bin" / f"cargo{suffix}"
    if fallback.is_file():
        return str(fallback)
    raise SystemExit("未找到 cargo，请先安装 Rust 工具链")


def host_platform() -> str:
    sys_name = py_platform.system().lower()
    mach = py_platform.machine().lower()
    arch = "arm64" if mach in ("arm64", "aarch64") else "amd64"
    return f"{sys_name}/{arch}"


def run(cmd, **kwargs):
    printable = " ".join(str(c) for c in cmd)
    print("+", printable, flush=True)
    subprocess.run([str(c) for c in cmd], check=True, **kwargs)


def build(args) -> int:
    try:
        goos, goarch = args.platform.split("/", 1)
    except ValueError:
        print(f"--platform 需要 <os>/<arch>，收到 {args.platform!r}", file=sys.stderr)
        return 2
    if args.platform not in TARGET_MAP:
        print("只支持 windows/darwin/linux", file=sys.stderr)
        return 2

    version = args.version.lstrip("v")
    outdir = Path(args.out).resolve()
    outdir.mkdir(parents=True, exist_ok=True)

    cargo = find_cargo()
    env = dict(os.environ)
    env["PATH"] = str(Path(cargo).parent) + os.pathsep + env.get("PATH", "")
    env["SCI_VERSION"] = version
    if goos == "darwin":
        env.setdefault("MACOSX_DEPLOYMENT_TARGET", "11.0")

    target_triple = TARGET_MAP[args.platform]
    use_target_flag = args.platform != host_platform()

    cmd = [cargo, "build", "--release", "--features", "desktop"]
    if use_target_flag:
        cmd.extend(["--target", target_triple])

    run(cmd, cwd=CORE, env=env)

    ext = ".exe" if goos == "windows" else ""
    rel_dir = CORE / "target" / (target_triple if use_target_flag else "") / "release"
    built_bin = rel_dir / f"{CRATE_BIN}{ext}"
    if not built_bin.is_file():
        print(f"cargo build 完成，但未找到 {built_bin}", file=sys.stderr)
        return 1

    binary = outdir / f"{APP_NAME}{ext}"
    shutil.copy2(built_bin, binary)
    if goos != "windows":
        binary.chmod(0o755)
    print(f"可执行文件：{binary}（{binary.stat().st_size / 1048576:.1f} MB）", flush=True)

    if goos != "darwin":
        return 0

    app = outdir / f"{APP_NAME}.app"
    if app.exists():
        shutil.rmtree(app)
    macos_dir = app / "Contents" / "MacOS"
    macos_dir.mkdir(parents=True)
    shutil.move(str(binary), macos_dir / APP_NAME)

    meta = dict(INFO_PLIST)
    meta["CFBundleShortVersionString"] = version
    meta["CFBundleVersion"] = version
    with (app / "Contents" / "Info.plist").open("wb") as fh:
        plistlib.dump(meta, fh)

    logo_png = CORE / "web" / "logo.png"
    if logo_png.is_file():
        res_dir = app / "Contents" / "Resources"
        res_dir.mkdir(parents=True, exist_ok=True)
        png_bytes = logo_png.read_bytes()
        chunk = b"ic08" + (8 + len(png_bytes)).to_bytes(4, "big") + png_bytes
        icns_bytes = b"icns" + (8 + len(chunk)).to_bytes(4, "big") + chunk
        icns_path = res_dir / "AppIcon.icns"
        icns_path.write_bytes(icns_bytes)
        icns_path.chmod(0o644)

    if shutil.which("codesign"):
        run(["codesign", "--force", "--deep", "--sign", "-", app])
    print(f"App：{app}", flush=True)

    if args.dmg and shutil.which("hdiutil"):
        dmg = outdir / f"{APP_NAME}-macOS-{goarch}.dmg"
        if dmg.exists():
            dmg.unlink()
        run(["hdiutil", "create", "-volname", "Steam 收藏整理",
             "-srcfolder", app, "-ov", "-format", "UDZO", dmg])
        print(f"DMG：{dmg}", flush=True)
    return 0


def main() -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except AttributeError:
            pass

    parser = argparse.ArgumentParser(description="编译单文件桌面版（Rust）")
    parser.add_argument("--platform", default="windows/amd64",
                        choices=list(TARGET_MAP.keys()))
    parser.add_argument("--version", default="0.0.0", help="注入 SCI_VERSION，通常传标签去 v")
    parser.add_argument("--out", default=str(ROOT / "dist"), help="产物目录")
    parser.add_argument("--dmg", action="store_true", help="macOS 额外生成 DMG")
    return build(parser.parse_args())


if __name__ == "__main__":
    sys.exit(main())
