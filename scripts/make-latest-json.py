#!/usr/bin/env python3
"""汇总 Tauri updater 的 latest.json。

输入：
  --version   版本号（如 1.12.0），决定 Release tag 与 Windows 安装包文件名
  --mac-tar   macOS 更新包路径（tauri build 产物 *.app.tar.gz）
  --mac-sig   macOS 更新包签名路径（同目录下的 *.app.tar.gz.sig）
  --win-sig   Windows 安装包签名路径（从 Release 下载的 *.exe.sig）
  -o          输出路径（默认 latest.json）

说明：
  - macOS 的 tar.gz 是通用包（arm64 + x86_64），所以清单里同时写
    darwin-aarch64 与 darwin-x86_64，两者指向同一个下载地址与签名；
    Apple Silicon 上运行的切片按 aarch64 查表，Intel 按 x86_64 查表。
  - 更新说明从 CHANGELOG.md 里对应版本的条目提取为纯文本。
"""

import argparse
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def read_notes(version: str) -> str:
    changelog = ROOT / "CHANGELOG.md"
    text = changelog.read_text(encoding="utf-8")
    pattern = re.compile(rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|\Z)", re.M | re.S)
    match = pattern.search(text)
    if not match:
        return ""
    lines: list[str] = []
    for raw in match.group(1).splitlines():
        line = raw.strip()
        if not line or line.startswith("### "):
            continue
        line = line.lstrip("- ").strip()
        line = line.replace("**", "").replace("`", "")
        lines.append(f"· {line}")
    return "\n".join(lines)


def read_sig(path: Path) -> str:
    if not path.is_file():
        sys.exit(f"找不到签名文件：{path}")
    sig = path.read_text(encoding="utf-8").strip()
    if not sig:
        sys.exit(f"签名文件是空的：{path}")
    return sig


def main() -> None:
    parser = argparse.ArgumentParser(description="生成 Tauri updater 的 latest.json")
    parser.add_argument("--version", required=True)
    parser.add_argument("--repo", default="onlyveyou/wb-checkin")
    parser.add_argument("--mac-tar", required=True, type=Path)
    parser.add_argument("--mac-sig", required=True, type=Path)
    parser.add_argument("--win-sig", required=True, type=Path)
    parser.add_argument("--notes-file", type=Path, help="自定义更新说明文件（默认从 CHANGELOG.md 提取）")
    parser.add_argument("-o", "--output", default=str(ROOT / "latest.json"), type=Path)
    args = parser.parse_args()

    version = args.version
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        sys.exit(f"版本号必须是 x.y.z：{version}")
    if not args.mac_tar.is_file():
        sys.exit(f"找不到 macOS 更新包：{args.mac_tar}")

    win_exe = args.win_sig.name
    if not win_exe.endswith(".sig"):
        sys.exit(f"Windows 签名文件名应以 .sig 结尾：{win_exe}")
    win_exe = win_exe[: -len(".sig")]

    base_url = f"https://github.com/{args.repo}/releases/download/v{version}"
    mac_url = f"{base_url}/{args.mac_tar.name}"
    win_url = f"{base_url}/{win_exe}"

    mac_sig = read_sig(args.mac_sig)
    win_sig = read_sig(args.win_sig)

    if args.notes_file:
        notes = args.notes_file.read_text(encoding="utf-8").strip()
    else:
        notes = read_notes(version)
    if not notes:
        notes = f"WB-Checkin v{version}"

    manifest = {
        "version": version,
        "notes": notes,
        "pub_date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {
            "darwin-aarch64": {"signature": mac_sig, "url": mac_url},
            "darwin-x86_64": {"signature": mac_sig, "url": mac_url},
            "windows-x86_64": {"signature": win_sig, "url": win_url},
        },
    }

    args.output.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"已生成 {args.output}")
    print(f"  macOS:   {mac_url}")
    print(f"  Windows: {win_url}")


if __name__ == "__main__":
    main()
