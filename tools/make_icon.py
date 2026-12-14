"""make_icon.py <image> [out]: any image -> asi/out/icon_rgba.bin, the wheel icon the DLL uploads (256x256 straight RGBA8,
row-major, 262144 bytes). Resized with Lanczos if needed; transparency kept (the wheel composites it)."""
import sys, os
from PIL import Image
HERE = os.path.dirname(os.path.abspath(__file__))
src = sys.argv[1]; out = sys.argv[2] if len(sys.argv) > 2 else os.path.join(HERE, "..", "asi", "out", "icon_rgba.bin")
im = Image.open(src).convert("RGBA")
if im.size != (256, 256): im = im.resize((256, 256), Image.LANCZOS)
open(out, "wb").write(im.tobytes()); print(f"{src} ({Image.open(src).size}) -> {os.path.abspath(out)}: 262144 bytes")
