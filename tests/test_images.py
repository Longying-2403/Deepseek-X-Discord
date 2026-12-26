"""图片：给模型看的缩小版，和真的要发出去的那一份。"""

import base64
import io
import unittest

import helpers  # noqa: F401  (设置 sys.path)
from PIL import Image

from dsbot import images
from dsbot.images import is_animated, to_data_uri, upload_ready


def png(color=(255, 0, 0), size=(8, 8)) -> bytes:
    if Image is None:
        raise unittest.SkipTest("需要 Pillow")
    out = io.BytesIO()
    Image.new("RGB", size, color).save(out, format="PNG")
    return out.getvalue()


class Previews(unittest.TestCase):
    def _encode(self, img, fmt):
        buf = io.BytesIO()
        img.save(buf, format=fmt)
        return buf.getvalue()

    def _decode(self, uri):
        self.assertTrue(uri.startswith("data:image/jpeg;base64,"))
        return Image.open(io.BytesIO(base64.b64decode(uri.split(",", 1)[1])))

    def test_resize_and_flatten(self):
        cases = [
            (Image.new("RGBA", (3000, 1500), (255, 0, 0, 0)), "PNG"),
            (Image.new("P", (800, 600)), "GIF"),
            (Image.new("RGB", (4000, 3000), (0, 128, 255)), "JPEG"),
            (Image.new("RGB", (200, 100)), "WEBP"),
        ]
        for img, fmt in cases:
            out = self._decode(to_data_uri(self._encode(img, fmt), max_side=512))
            self.assertLessEqual(max(out.size), 512, fmt)
            self.assertEqual(out.mode, "RGB")

    def test_garbage_and_huge(self):
        self.assertIsNone(to_data_uri(b"not an image"))
        self.assertIsNone(to_data_uri(b""))

    def test_png_has_a_smaller_pixel_limit_than_jpeg(self):
        def encode(fmt):
            buf = io.BytesIO()
            Image.new("RGB", (20, 20), "red").save(buf, format=fmt)
            return buf.getvalue()

        old = images.FULL_DECODE_MAX_PIXELS
        images.FULL_DECODE_MAX_PIXELS = 100  # 20×20 = 400 像素
        try:
            with self.assertLogs("dsbot.images", "INFO"):
                self.assertIsNone(images.to_data_uri(encode("PNG")))  # 只能整张解码的：超了就跳过
            self.assertIsNotNone(images.to_data_uri(encode("JPEG")))  # JPEG 能缩小解码：还是 4000 万像素的上限
            mpo = io.BytesIO()
            Image.new("RGB", (20, 20), "red").save(mpo, format="MPO", save_all=True, append_images=[Image.new("RGB", (20, 20))])
            self.assertIsNotNone(images.to_data_uri(mpo.getvalue()))  # 手机拍的 MPO 也是 JPEG
        finally:
            images.FULL_DECODE_MAX_PIXELS = old


class UploadReady(unittest.TestCase):
    """要发出去的图：模型看到的和群友看到的要一样，也不能超过上传上限。"""

    def test_plain_small_pictures_go_out_untouched(self):
        raw = png()
        self.assertEqual(upload_ready(raw, 1_000_000), (raw, "image/png"))

    def test_transparency_is_flattened_like_the_preview(self):
        alpha = io.BytesIO()
        Image.new("RGBA", (8, 8), (255, 255, 255, 0)).save(alpha, format="PNG")  # 透明底上的白字之类
        key = io.BytesIO()
        Image.new("RGB", (8, 8), (255, 255, 255)).save(key, format="PNG", transparency=(255, 255, 255))  # 指定某个颜色透明
        for raw in (alpha.getvalue(), key.getvalue()):
            data, mime = upload_ready(raw, 1_000_000)
            self.assertEqual(mime, "image/jpeg")
            with Image.open(io.BytesIO(data)) as img:
                self.assertEqual(img.convert("RGB").getpixel((0, 0)), (255, 255, 255))  # 铺了白底
            self.assertIsNotNone(to_data_uri(raw, 64))

    def test_too_big_is_shrunk_or_dropped(self):
        noisy = Image.effect_noise((2600, 2600), 100).convert("RGB")
        buf = io.BytesIO()
        noisy.save(buf, format="PNG")
        raw = buf.getvalue()
        data, mime = upload_ready(raw, 2_000_000)
        self.assertEqual(mime, "image/jpeg")
        self.assertLessEqual(len(data), 2_000_000)
        self.assertIsNone(upload_ready(raw, 1_000))  # 怎么缩都放不下
        self.assertIsNone(upload_ready(b"not an image", 1_000_000))

    def test_opaque_alpha_channel_goes_out_untouched(self):
        buf = io.BytesIO()
        Image.new("RGBA", (8, 8), (10, 20, 30, 255)).save(buf, format="PNG")  # 截图常这样存：有 alpha 通道但全不透明
        self.assertEqual(upload_ready(buf.getvalue(), 1_000_000), (buf.getvalue(), "image/png"))
        pal = Image.new("P", (8, 8), 0)
        pal.putpalette([200, 0, 0, 0, 200, 0] + [0] * 762)
        buf = io.BytesIO()
        pal.save(buf, format="PNG", transparency=1)  # 指定了透明色、但没用到
        self.assertEqual(upload_ready(buf.getvalue(), 1_000_000)[1], "image/png")

    def test_extremely_wide_picture_is_shrunk(self):
        buf = io.BytesIO()
        Image.new("RGBA", (66000, 20), (0, 0, 0, 0)).save(buf, format="PNG")  # JPEG 最多 65500 像素宽
        self.assertIsNotNone(to_data_uri(buf.getvalue(), 512))
        data, mime = upload_ready(buf.getvalue(), 1_000_000)
        with Image.open(io.BytesIO(data)) as img:
            self.assertEqual((mime, img.width), ("image/jpeg", 2048))

    def test_sixteen_bit_grayscale(self):
        import base64

        gray = Image.new("I;16", (8, 8), 0x4000)  # 16 位灰度：直接转 RGB 会全变白
        buf = io.BytesIO()
        gray.save(buf, format="PNG")
        uri = to_data_uri(buf.getvalue(), 64)
        with Image.open(io.BytesIO(base64.b64decode(uri.split(",", 1)[1]))) as img:
            self.assertLess(img.convert("L").getpixel((0, 0)), 100)
        self.assertEqual(upload_ready(buf.getvalue(), 1_000_000), (buf.getvalue(), "image/png"))  # 原图浏览器能正常显示
        buf = io.BytesIO()
        gray.save(buf, format="PNG", transparency=0x4000)
        data, mime = upload_ready(buf.getvalue(), 1_000_000)  # 透明色缩成 8 位后对不上：和给模型看的一样，当不透明
        self.assertEqual(mime, "image/jpeg")
        with Image.open(io.BytesIO(data)) as img:
            self.assertLess(img.convert("L").getpixel((0, 0)), 100)

    def test_multi_picture_jpeg_is_not_animated(self):
        out = io.BytesIO()
        Image.new("RGB", (8, 8), (200, 10, 10)).save(out, format="MPO", save_all=True, append_images=[Image.new("RGB", (8, 8))])
        self.assertFalse(is_animated(out.getvalue()))  # 立体照片、HDR 增益图：看第一张就行
        gif = io.BytesIO()
        Image.new("RGB", (8, 8), (255, 0, 0)).save(gif, format="GIF", save_all=True, append_images=[Image.new("RGB", (8, 8), (0, 0, 255))])
        self.assertTrue(is_animated(gif.getvalue()))


if __name__ == "__main__":
    unittest.main()
