"""Compare GH.OS.T's image decoders and JPEG encoder with Pillow.

    cargo build --release && python test.py

Generates GIF, WebP, TIFF, ICO and JPEG test files with Pillow, decodes them with the kernel's
code (target/release/imgtest), and checks the pixels: exact for lossless formats, by PSNR for
lossy ones.
"""
import math, os, subprocess, sys, tempfile
from PIL import Image, ImageDraw, ImageOps

TOOL = os.path.join(os.path.dirname(__file__), 'target', 'release', 'imgtest')
TMP = tempfile.mkdtemp(prefix='imgtest')
fails = 0


def picture(w=97, h=61, alpha=False):
    """A busy test picture: gradients, shapes, text-like edges."""
    im = Image.new('RGBA' if alpha else 'RGB', (w, h))
    px = im.load()
    for y in range(h):
        for x in range(w):
            c = ((x * 255) // w, (y * 255) // h, ((x + y) * 7) % 256)
            px[x, y] = c + ((x * 4) % 256,) if alpha else c
    d = ImageDraw.Draw(im)
    d.ellipse((10, 8, 50, 40), fill=(255, 40, 40, 255) if alpha else (255, 40, 40))
    d.rectangle((55, 20, 90, 55), outline=(0, 0, 0, 255) if alpha else (0, 0, 0), width=3)
    d.line((0, h - 1, w - 1, 0), fill=(255, 255, 255, 255) if alpha else (255, 255, 255), width=2)
    return im


def ours(path):
    out = path + '.raw'
    r = subprocess.run([TOOL, 'decode', path, out], capture_output=True, text=True).stdout.strip()
    if not r.startswith('ok'):
        return r, None
    data = open(out, 'rb').read()
    nl = data.index(b'\n')
    w, h, n = map(int, data[:nl].split())
    body = data[nl + 1:]
    frames = [Image.frombytes('RGBA', (w, h), body[i * w * h * 4:(i + 1) * w * h * 4]) for i in range(n)]
    return r, frames


def diff(a, b):
    """(max channel difference, PSNR) over RGB, ignoring fully transparent pixels in both."""
    a, b = a.convert('RGBA'), b.convert('RGBA')
    if a.size != b.size:
        return 999, 0
    mx, se, n = 0, 0, 0
    for (r1, g1, b1, a1), (r2, g2, b2, a2) in zip(a.getdata(), b.getdata()):
        if a1 == 0 and a2 == 0:
            continue
        for u, v in ((r1, r2), (g1, g2), (b1, b2), (a1, a2)):
            mx = max(mx, abs(u - v))
            se += (u - v) ** 2
            n += 1
    psnr = 99 if se == 0 else 10 * math.log10(255 * 255 / (se / max(n, 1)))
    return mx, psnr


def check(name, path, ref_frames, exact=True, min_psnr=0):
    global fails
    r, got = ours(path)
    if got is None:
        print(f'FAIL {name}: {r}')
        fails += 1
        return
    if len(got) != len(ref_frames):
        print(f'FAIL {name}: {len(got)} frames, Pillow has {len(ref_frames)}  ({r})')
        fails += 1
        return
    worst = (0, 99)
    for g, ref in zip(got, ref_frames):
        mx, p = diff(g, ref)
        worst = (max(worst[0], mx), min(worst[1], p))
    ok = worst[0] == 0 if exact else worst[1] >= min_psnr
    print(f'{"ok  " if ok else "FAIL"} {name}: max diff {worst[0]}, PSNR {worst[1]:.1f} dB  [{r[3:]}]')
    if not ok:
        fails += 1


def pillow_frames(path):
    im = Image.open(path)
    frames = []
    try:
        while True:
            frames.append(im.convert('RGBA'))
            im.seek(im.tell() + 1)
    except EOFError:
        pass
    return frames


def p(name):
    return os.path.join(TMP, name)


# ---------------------------------------------------------------- GIF
base = picture()
pal = base.quantize(64)
pal.save(p('still.gif'))
check('GIF still', p('still.gif'), pillow_frames(p('still.gif')))
pal.save(p('interlaced.gif'), interlace=True)
check('GIF interlaced', p('interlaced.gif'), pillow_frames(p('interlaced.gif')))
t = picture(alpha=True)
t.putalpha(Image.eval(t.getchannel('A'), lambda v: 0 if v < 128 else 255))
t.save(p('transparent.gif'), transparency=0)
check('GIF transparency', p('transparent.gif'), pillow_frames(p('transparent.gif')))
frames = []
for i in range(5):
    f = Image.new('RGB', (80, 50), (20, 20, 40))
    ImageDraw.Draw(f).ellipse((i * 12, 10, i * 12 + 25, 35), fill=(255, 200 - i * 30, 40))
    frames.append(f)
for disposal in (0, 1, 2):
    frames[0].save(p(f'anim{disposal}.gif'), save_all=True, append_images=frames[1:], duration=[70, 80, 90, 100, 110], loop=0, disposal=disposal, optimize=True)
    check(f'GIF animated (disposal {disposal})', p(f'anim{disposal}.gif'), pillow_frames(p(f'anim{disposal}.gif')))

# ---------------------------------------------------------------- WebP
picture().save(p('lossless.webp'), lossless=True)
check('WebP lossless', p('lossless.webp'), [Image.open(p('lossless.webp')).convert('RGBA')])
picture(alpha=True).save(p('lossless_alpha.webp'), lossless=True)
check('WebP lossless + alpha', p('lossless_alpha.webp'), [Image.open(p('lossless_alpha.webp')).convert('RGBA')])
picture(240, 160).save(p('lossy.webp'), quality=80)
check('WebP lossy', p('lossy.webp'), [Image.open(p('lossy.webp')).convert('RGBA')], exact=False, min_psnr=35)
picture(240, 160, alpha=True).save(p('lossy_alpha.webp'), quality=80)
check('WebP lossy + alpha', p('lossy_alpha.webp'), [Image.open(p('lossy_alpha.webp')).convert('RGBA')], exact=False, min_psnr=35)
frames[0].save(p('anim.webp'), save_all=True, append_images=frames[1:], duration=100, loop=0, lossless=True)
check('WebP animated', p('anim.webp'), pillow_frames(p('anim.webp')))

# ---------------------------------------------------------------- TIFF
for comp in ('raw', 'tiff_lzw', 'tiff_deflate', 'packbits', 'jpeg'):
    for mode in ('RGB', 'RGBA', 'L', '1', 'P', 'CMYK'):
        if comp == 'jpeg' and mode not in ('RGB', 'L'):
            continue
        im = picture(alpha=(mode == 'RGBA'))
        im = im.convert(mode) if mode not in ('RGB', 'RGBA', 'P') else (im.quantize(32) if mode == 'P' else im)
        f = p(f'{comp}_{mode}.tif')
        try:
            im.save(f, compression=None if comp == 'raw' else comp)
        except Exception as e:
            print(f'skip TIFF {comp} {mode}: {e}')
            continue
        check(f'TIFF {comp} {mode}', f, [Image.open(f).convert('RGBA')], exact=(comp != 'jpeg'), min_psnr=30)
# tiled + predictor via libtiff options
im = picture(130, 90)
try:
    im.save(p('tiled.tif'), compression='tiff_lzw', tile=(32, 32))
    check('TIFF tiled LZW', p('tiled.tif'), [Image.open(p('tiled.tif')).convert('RGBA')])
except Exception as e:
    print('skip TIFF tiled:', e)
try:
    im.save(p('predictor.tif'), compression='tiff_adobe_deflate', tiffinfo={317: 2})
    check('TIFF deflate + predictor', p('predictor.tif'), [Image.open(p('predictor.tif')).convert('RGBA')])
except Exception as e:
    print('skip TIFF predictor:', e)

# ---------------------------------------------------------------- ICO
picture(64, 64, alpha=True).save(p('png.ico'), sizes=[(16, 16), (32, 32), (64, 64)])
check('ICO (PNG entries)', p('png.ico'), [Image.open(p('png.ico')).convert('RGBA')])
try:
    picture(48, 48, alpha=True).save(p('bmp.ico'), sizes=[(16, 16), (48, 48)], bitmap_format='bmp')
    ref = Image.open(p('bmp.ico'))
    ref.size = (48, 48)
    check('ICO (bitmap entries)', p('bmp.ico'), [ref.convert('RGBA')])
except Exception as e:
    print('skip ICO bmp:', e)

# ---------------------------------------------------------------- JPEG EXIF orientation
for o in (3, 6, 8):
    im = picture(120, 80)
    ex = Image.Exif()
    ex[0x0112] = o
    im.save(p(f'exif{o}.jpg'), quality=92, exif=ex)
    check(f'JPEG EXIF orientation {o}', p(f'exif{o}.jpg'), [ImageOps.exif_transpose(Image.open(p(f'exif{o}.jpg'))).convert('RGBA')], exact=False, min_psnr=38)

# ---------------------------------------------------------------- JPEG encoder
for q in (50, 85, 95):
    src = picture(203, 147, alpha=False).convert('RGBA')
    raw = p(f'src{q}.raw')
    with open(raw, 'wb') as fh:
        fh.write(f'{src.width} {src.height}\n'.encode() + src.tobytes())
    out = p(f'enc{q}.jpg')
    r = subprocess.run([TOOL, 'jpeg', raw, str(q), out], capture_output=True, text=True).stdout.strip()
    try:
        dec = Image.open(out)
        dec.load()
        mx, ps = diff(dec, src)
        # as good as Pillow's (libjpeg's) encoder at the same quality and subsampling, within 1 dB
        ref = p(f'pillow{q}.jpg')
        src.convert('RGB').save(ref, quality=q, subsampling=0 if q >= 90 else 2)
        need = diff(Image.open(ref), src)[1] - 1.0
        ok = ps >= need
        print(f'{"ok  " if ok else "FAIL"} JPEG encode q{q}: PSNR {ps:.1f} dB (need {need}), {os.path.getsize(out)} bytes, Pillow reads it as {dec.mode} {dec.size}')
        fails += 0 if ok else 1
    except Exception as e:
        print(f'FAIL JPEG encode q{q}: Pillow can\'t read it: {e} ({r})')
        fails += 1

# ---------------------------------------------------------------- resize (box filter)
# Pillow's BOX filter weighs partly-covered edge pixels; ours gives each pixel to one target
# pixel, so they differ slightly: near-exact for whole-number factors, and well ahead of
# nearest-neighbour (what GH.OS.T used before) otherwise.
big = picture(400, 300, alpha=True)
big.save(p('big.png'))
on_black = lambda im: Image.alpha_composite(Image.new('RGBA', im.size, (0, 0, 0, 255)), im)
for (w, h) in ((100, 75), (96, 72), (37, 23), (400, 300), (800, 50)):
    ref = big.resize((w, h), Image.Resampling.BOX, reducing_gap=None)
    need = 50 if 400 % w == 0 and 300 % h == 0 else diff(on_black(big.resize((w, h), Image.Resampling.NEAREST)), on_black(ref))[1] + 4
    out = p(f'resize{w}x{h}.raw')
    r = subprocess.run([TOOL, 'resize', p('big.png'), str(w), str(h), out], capture_output=True, text=True).stdout.strip()
    if not r.startswith('ok'):
        print(f'FAIL resize {w}x{h}: {r}')
        fails += 1
        continue
    data = open(out, 'rb').read()
    got = Image.frombytes('RGBA', (w, h), data[data.index(b'\n') + 1:])
    # compare composited, the way both are shown
    mx, ps = diff(on_black(got), on_black(ref))
    ok = ps >= need
    print(f'{"ok  " if ok else "FAIL"} resize 400x300 -> {w}x{h}: PSNR {ps:.1f} dB (need {need:.1f})  [{r[3:]}]')
    fails += 0 if ok else 1

print('\nall passed' if fails == 0 else f'\n{fails} FAILED')
sys.exit(1 if fails else 0)
