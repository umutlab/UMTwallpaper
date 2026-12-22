"""Draws icon.ico and icon.png: two screens, the front one with a horizon. Needs Pillow."""
from pathlib import Path
from PIL import Image, ImageDraw

S = 1024
img = Image.new("RGBA", (S, S))
d = ImageDraw.Draw(img)
d.rounded_rectangle((560, 90, 930, 700), 80, fill="#3A3F45")
d.rounded_rectangle((60, 270, 830, 850), 110, fill="#17191C")
mask = Image.new("L", (S, S))
ImageDraw.Draw(mask).rounded_rectangle((110, 320, 780, 800), 66, fill=255)
view = Image.new("RGBA", (S, S), "#FFB454")
v = ImageDraw.Draw(view)
v.ellipse((330, 420, 560, 650), fill="#FFF1DC")
v.polygon([(110, 700), (330, 560), (520, 690), (640, 610), (780, 700), (780, 800), (110, 800)], fill="#2B5D5A")
img.paste(view, (0, 0), mask)
here = Path(__file__).parent
img.resize((256, 256), Image.LANCZOS).save(here / "icon.png")
img.save(here / "icon.ico", sizes=[(n, n) for n in (16, 20, 24, 32, 48, 64, 256)])
