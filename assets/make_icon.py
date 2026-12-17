# Regenerate with: python assets/make_icon.py assets
#
# Renders the FileForge icon in two monochrome variants:
#   icon_dark.png  - white folder on a black tile  (dark theme; also the exe icon)
#   icon_light.png - black folder on a white tile  (light theme)
import sys
from PIL import Image, ImageDraw

S = 1024  # drawn large, downsampled for clean edges
out_dir = sys.argv[1]


def shape_mask():
    """Plain folder silhouette."""
    folder = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(folder)
    d.rounded_rectangle((150, 230, 450, 350), 46, fill=255)  # tab
    d.rounded_rectangle((150, 290, 874, 810), 64, fill=255)  # body
    # gap between back and front panel, a thin line that reads as the folder's lip
    d.rounded_rectangle((150, 372, 874, 386), 7, fill=0)

    return folder


def render(tile_rgb, fg_rgb, border_rgb=None):
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((24, 24, S - 24, S - 24), 220, fill=tile_rgb + (255,),
                        outline=(border_rgb + (255,)) if border_rgb else None, width=18 if border_rgb else 0)
    img.paste(fg_rgb + (255,), (0, 0), shape_mask())
    return img


dark = render((14, 14, 16), (245, 245, 245), border_rgb=(70, 70, 76))
light = render((250, 250, 250), (18, 18, 20), border_rgb=(200, 200, 204))
dark.resize((512, 512), Image.LANCZOS).save(f"{out_dir}/icon_dark.png")
light.resize((512, 512), Image.LANCZOS).save(f"{out_dir}/icon_light.png")
dark.resize((256, 256), Image.LANCZOS).save(
    f"{out_dir}/icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])

if "--preview" in sys.argv:
    sheet = Image.new("RGBA", (1000, 320), (32, 32, 36, 255))
    ImageDraw.Draw(sheet).rectangle((0, 160, 1000, 320), fill=(243, 243, 243, 255))
    x = 10
    for s in (128, 64, 48, 32, 24, 16):
        for img, dx in ((dark, 0), (light, s + 8)):
            t = img.resize((s, s), Image.LANCZOS)
            sheet.alpha_composite(t, (x + dx, 14))
            sheet.alpha_composite(t, (x + dx, 174))
        x += 2 * s + 36
    sheet.save(sys.argv[sys.argv.index("--preview") + 1])
print("ok")
