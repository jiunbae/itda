# A long page of real text (the repo's own), 1920 wide, as raw BGRA: python sim_page.py out.raw
import sys, glob
from PIL import Image, ImageDraw, ImageFont
W, H = 1920, 12000
ui = ImageFont.truetype(r"C:\Windows\Fonts\segoeui.ttf", 16)
mono = ImageFont.truetype(r"C:\Windows\Fonts\consola.ttf", 15)
im = Image.new("RGB", (W, H), "white")
d = ImageDraw.Draw(im)
text = []
for f in ["README.md", "SECURITY.md"] + sorted(glob.glob("docs/*.md")): text += open(f, encoding="utf8").read().splitlines()
code = open("src/server.rs", encoding="utf8").read().splitlines()
d.rectangle([960, 0, W, H], fill=(30, 30, 30))
for i in range(H // 20):
    d.text((24, i * 20), text[i % len(text)][:115], fill=(25, 25, 25) if i % 7 else (0, 90, 200), font=ui)
    d.text((980, i * 20), code[i % len(code)][:112], fill=[(212, 212, 212), (156, 220, 254), (206, 145, 120)][i % 3], font=mono)
open(sys.argv[1], "wb").write(im.tobytes("raw", "BGRX"))
