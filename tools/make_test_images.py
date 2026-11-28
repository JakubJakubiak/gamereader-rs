"""Generate game-like dialog screenshots for OCR benchmarks (Polish text, glow, dark box)."""
import sys
from PIL import Image, ImageDraw, ImageFilter, ImageFont

LINES = [
    ("Geralt", "Nie mam czasu na takie bzdury. Gdzie jest twój przełożony?"),
    ("Zosia", "Wędrowcze, uważaj na wilki w lesie za młynem — ostatnio jest ich coraz więcej."),
    ("Kowal", "Za trzysta złotych naostrzę ci miecz, ale ani grosza mniej."),
]

FONTS = ["/System/Library/Fonts/Supplemental/Georgia.ttf", "/System/Library/Fonts/Supplemental/Arial.ttf",
         "C:/Windows/Fonts/georgia.ttf", "C:/Windows/Fonts/arial.ttf"]

def font(size):
    for f in FONTS:
        try:
            return ImageFont.truetype(f, size)
        except OSError:
            pass
    return ImageFont.load_default()

def render(name, text, out, w=1400, h=200, size=34):
    bg = Image.new("RGB", (w, h), (40, 70, 50))
    # fake game scene: gradient
    d = ImageDraw.Draw(bg)
    for y in range(h):
        d.line([(0, y), (w, y)], fill=(30 + y // 6, 50 + y // 8, 40))
    box = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    ImageDraw.Draw(box).rounded_rectangle([10, 10, w - 10, h - 10], 16, fill=(0, 0, 0, 170))
    bg = Image.alpha_composite(bg.convert("RGBA"), box)
    txt = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    td = ImageDraw.Draw(txt)
    f, fn = font(size), font(size - 4)
    td.text((40, 28), name + ":", font=fn, fill=(240, 200, 90, 255))
    # wrap
    words, lines, cur = text.split(), [], ""
    for wd in words:
        t = (cur + " " + wd).strip()
        if td.textlength(t, font=f) > w - 80:
            lines.append(cur); cur = wd
        else:
            cur = t
    lines.append(cur)
    for i, l in enumerate(lines):
        td.text((40, 72 + i * (size + 10)), l, font=f, fill=(255, 255, 255, 255))
    glow = txt.filter(ImageFilter.GaussianBlur(3))
    out_img = Image.alpha_composite(Image.alpha_composite(bg, glow), txt)
    out_img.convert("RGB").save(out)

if __name__ == "__main__":
    outdir = sys.argv[1] if len(sys.argv) > 1 else "testdata"
    for i, (n, t) in enumerate(LINES, 1):
        render(n, t, f"{outdir}/dialog{i}.png")
    with open(f"{outdir}/dialogi.txt", "w", encoding="utf-8") as fh:
        fh.write("Witaj w naszej wiosce.\n")
        for n, t in LINES:
            fh.write(t + "\n")
    with open(f"{outdir}/imiona.txt", "w", encoding="utf-8") as fh:
        fh.write("\n".join(n for n, _ in LINES) + "\n")
    print("ok")
