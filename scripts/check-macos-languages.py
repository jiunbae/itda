#!/usr/bin/env python3
"""Check that the app in a release zip asks macOS's questions in Korean and English.

    python3 scripts/check-macos-languages.py dist/Itda-macos-universal.zip

Looks inside the finished zip, after signing: both languages are there, complete, sealed by the
signature, and are what macOS picks for Korean, English and any other language.
"""
import json
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile

HANGUL = re.compile("[가-힣]")
# What NSBundle, and so macOS's prompt, picks for a person whose first language is each of these.
PICK = """ObjC.import('Foundation'); function run(a) {
  var b = $.NSBundle.bundleWithPath(a[0]), out = {};
  a.slice(1).forEach(function (l) { out[l] = ObjC.deepUnwrap($.NSBundle.preferredLocalizationsFromArrayForPreferences(b.localizations, $([l])))[0]; });
  return JSON.stringify(out); }"""


def check(app):
    contents = app / "Contents"
    info = plistlib.loads((contents / "Info.plist").read_bytes())
    asked = {k: v for k, v in info.items() if k.endswith("UsageDescription")}
    if "NSLocalNetworkUsageDescription" not in asked:
        raise ValueError("Info.plist does not say why Itda uses the local network")
    if info.get("CFBundleDevelopmentRegion") != "en":
        raise ValueError("Other languages must fall back to English")
    sealed = plistlib.loads((contents / "_CodeSignature/CodeResources").read_bytes())["files2"]
    text = {}
    for lang in ("en", "ko"):
        name = f"Resources/{lang}.lproj/InfoPlist.strings"
        if name not in sealed:
            raise ValueError(f"{name} is not in the signature")
        raw = subprocess.check_output(["plutil", "-convert", "xml1", "-o", "-", str(contents / name)])
        text[lang] = plistlib.loads(raw)
        if set(text[lang]) != set(asked) or not all(v.strip() for v in text[lang].values()):
            raise ValueError(f"{name} must translate exactly {sorted(asked)}")
    for key, base in asked.items():
        if HANGUL.search(base) or text["en"][key] != base:
            raise ValueError(f"{key}: English and the fallback in Info.plist must be the same English text")
        if not HANGUL.search(text["ko"][key]):
            raise ValueError(f"{key}: the Korean text is not Korean")
    subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)
    want = {"ko-KR": "ko", "en-US": "en", "en-GB": "en", "ja-JP": "en"}
    got = json.loads(subprocess.check_output(["osascript", "-l", "JavaScript", "-e", PICK, str(app), *want], text=True))
    if got != want:
        raise ValueError(f"macOS picks {got}, expected {want}")
    return text


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        subprocess.run(["ditto", "-x", "-k", sys.argv[1], folder], check=True)
        for lang, strings in check(Path(folder) / "Itda.app").items():
            print(lang, json.dumps(strings, ensure_ascii=False))
