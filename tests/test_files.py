"""PDF 和 Office 文档：用 python-docx / openpyxl / python-pptx / reportlab 现场生成真实文件来测。

这些库只是测试用来造文件的，bot 本身不依赖它们（Office 文件用标准库解析）。没装的话对应的测试会跳过。
文本、图片和扫描件的页面图由 Rust 读，在 rust/src/files/tests.rs 里测。
"""

import datetime
import io
import json
import os
import unittest
import zipfile

import helpers  # noqa: F401  (设置 sys.path)

from dsbot import files
from dsbot.files import extract_bytes


def need(module):
    try:
        return __import__(module)
    except ImportError:
        raise unittest.SkipTest(f"没装 {module}")


class Office(unittest.TestCase):
    def test_docx(self):
        docx = need("docx")
        d = docx.Document()
        d.add_heading("周报", 1)
        d.add_paragraph("本周完成：登录页。")
        d.add_paragraph("跟进合同", style="List Bullet")
        t = d.add_table(rows=2, cols=2)
        t.cell(0, 0).text, t.cell(0, 1).text = "项目", "进度"
        t.cell(1, 0).text, t.cell(1, 1).text = "登录页", "90%"
        buf = io.BytesIO()
        d.save(buf)
        r = extract_bytes(buf.getvalue(), "docx", 20000)
        self.assertEqual(r["kind"], "Word 文档")
        self.assertEqual(r["text"], "## 周报\n本周完成：登录页。\n• 跟进合同\n项目 | 进度\n登录页 | 90%")

    def test_xlsx(self):
        openpyxl = need("openpyxl")
        wb = openpyxl.Workbook()
        ws = wb.active
        ws.title = "开支"
        ws.append(["日期", "项目", "金额"])
        ws.append([datetime.date(2026, 10, 1), "火锅", 268.5])
        ws.append([datetime.datetime(2026, 10, 3, 19, 30), "电影", 120])
        ws["Z5"] = "远处"
        ws2 = wb.create_sheet("备注")
        ws2["A1"] = "AA 制"
        ws2["B2"] = True
        buf = io.BytesIO()
        wb.save(buf)
        r = extract_bytes(buf.getvalue(), "xlsx", 20000)
        self.assertEqual(
            r["text"],
            "[工作表：开支]\n日期 | 项目 | 金额\n2026-10-01 | 火锅 | 268.5\n2026-10-03 19:30 | 电影 | 120\nZ5=远处\n\n"
            "[工作表：备注]\nAA 制\n | TRUE",
        )
        self.assertEqual(r["detail"], "共 2 个工作表")

    def test_xlsx_truncated(self):
        openpyxl = need("openpyxl")
        wb = openpyxl.Workbook()
        for i in range(500):
            wb.active.append([f"第{i}行", "x" * 30])
        buf = io.BytesIO()
        wb.save(buf)
        r = extract_bytes(buf.getvalue(), "xlsx", 2000)
        self.assertLessEqual(len(r["text"]), 2100)
        self.assertIn("只读了前面一部分", r["detail"])

    def test_pptx(self):
        pptx = need("pptx")
        prs = pptx.Presentation()
        s1 = prs.slides.add_slide(prs.slide_layouts[1])
        s1.shapes.title.text = "第一页"
        s1.placeholders[1].text = "要点一\n要点二"
        s2 = prs.slides.add_slide(prs.slide_layouts[5])
        s2.shapes.title.text = "总结"
        buf = io.BytesIO()
        prs.save(buf)
        r = extract_bytes(buf.getvalue(), "pptx", 20000)
        self.assertEqual(r["text"], "[第 1 页]\n第一页\n要点一\n要点二\n\n[第 2 页]\n总结")
        self.assertEqual(r["detail"], "共 2 页")

    def test_zip_bomb_is_refused(self):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
            z.writestr("word/document.xml", " " * (files.MAX_XML_BYTES + 1))
        self.assertLess(len(buf.getvalue()), 100_000)  # 压缩后很小，解压后超大
        self.assertEqual(extract_bytes(buf.getvalue(), "docx", 1000), {"error": "文件里的内容太大了，读不了"})

    def test_broken_files(self):
        self.assertEqual(extract_bytes(b"not a zip", "docx", 1000), {"error": "文件损坏了，打不开"})
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr("word/document.xml", "<w:document")
        self.assertIn("error", extract_bytes(buf.getvalue(), "docx", 1000))


class Pdf(unittest.TestCase):
    def setUp(self):
        need("pypdf")
        self.reportlab = need("reportlab")

    def _pdf(self, pages, **kw):
        from reportlab.pdfbase import pdfmetrics
        from reportlab.pdfbase.cidfonts import UnicodeCIDFont
        from reportlab.pdfgen import canvas

        pdfmetrics.registerFont(UnicodeCIDFont("STSong-Light"))
        buf = io.BytesIO()
        c = canvas.Canvas(buf, **kw)
        for lines in pages:
            for i, line in enumerate(lines):
                c.setFont("STSong-Light", 12)
                c.drawString(72, 750 - 20 * i, line)
            c.showPage()
        c.save()
        return buf.getvalue()

    def test_text_pdf(self):
        raw = self._pdf([["第一页：今天下午三点开会，请提前看一下这份资料。", "Hello PDF"], ["第二页：会后把意见发给我，周五之前汇总。"]])
        r = extract_bytes(raw, "pdf", 20000)
        self.assertEqual(
            r["text"],
            "[第 1 页]\n第一页：今天下午三点开会，请提前看一下这份资料。\nHello PDF\n\n[第 2 页]\n第二页：会后把意见发给我，周五之前汇总。",
        )
        self.assertEqual(r["detail"], "共 2 页")
        self.assertNotIn("scan", r)

    def test_truncated_pdf(self):
        raw = self._pdf([[f"第{p}页第{i}行" + "字" * 30 for i in range(30)] for p in range(10)])
        r = extract_bytes(raw, "pdf", 3000)
        self.assertLessEqual(len(r["text"]), 3000)
        self.assertRegex(r["detail"], r"^共 10 页，文字只读到第 \d 页$")

    def test_encrypted(self):
        from reportlab.lib.pdfencrypt import StandardEncryption

        locked = self._pdf([["秘密"]], encrypt=StandardEncryption("user-pw", "owner-pw"))
        self.assertEqual(extract_bytes(locked, "pdf", 1000), {"error": "PDF 有打开密码，读不了"})
        restricted = self._pdf([["只限制了打印"]], encrypt=StandardEncryption("", "owner-pw", canPrint=0))
        self.assertIn("只限制了打印", extract_bytes(restricted, "pdf", 1000)["text"])

    def test_pages_without_text_are_left_to_be_viewed(self):
        """文字很少的多半是扫描件：告诉主程序去看页面，图由它画。"""
        from reportlab.pdfgen import canvas

        for pages, text in ((4, ""), (1, ""), (2, "附图")):
            buf = io.BytesIO()
            c = canvas.Canvas(buf)
            for _ in range(pages):
                c.rect(100, 100, 300, 300, fill=1)
                c.showPage()
            c.save()
            raw = self._pdf([[text]] * pages) if text else buf.getvalue()
            r = extract_bytes(raw, "pdf", 20000)
            self.assertEqual((r["scan"], r["detail"], "error" in r), (True, f"共 {pages} 页", False))
            self.assertEqual(bool(r["text"]), bool(text))

    def test_corrupt(self):
        self.assertEqual(extract_bytes(b"%PDF-1.4 junk" * 20, "pdf", 1000), {"error": "PDF 损坏了，打不开"})


class ReviewFixes(unittest.TestCase):
    def test_password_protected_office(self):
        r = extract_bytes(files.OLE_MAGIC + b"\x00" * 500, "docx", 1000)
        self.assertIn("设了密码", r["error"])

    def test_docx_main_part_elsewhere(self):
        xml = (
            '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
            "<w:body><w:p><w:r><w:t>在别处</w:t></w:r></w:p></w:body></w:document>"
        )
        rels = (
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" '
            'Target="word/document2.xml"/></Relationships>'
        )
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr("_rels/.rels", rels)
            z.writestr("word/document2.xml", xml)
        self.assertEqual(extract_bytes(buf.getvalue(), "docx", 1000)["text"], "在别处")

    def test_docx_text_box_not_duplicated(self):
        ns = (
            'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"'
        )
        box = "<w:txbxContent><w:p><w:r><w:t>文本框里的话</w:t></w:r></w:p></w:txbxContent>"
        xml = (
            f"<w:document {ns}><w:body><w:p><w:r><w:t>正文</w:t></w:r><w:r><mc:AlternateContent>"
            f"<mc:Choice>{box}</mc:Choice><mc:Fallback>{box}</mc:Fallback></mc:AlternateContent></w:r></w:p>"
            "</w:body></w:document>"
        )
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr("word/document.xml", xml)
        self.assertEqual(extract_bytes(buf.getvalue(), "docx", 1000)["text"], "正文\n文本框里的话")

    def test_pptx_soft_line_break(self):
        pptx = need("pptx")
        prs = pptx.Presentation()
        slide = prs.slides.add_slide(prs.slide_layouts[5])
        slide.shapes.title.text = "Price:\vfree"
        buf = io.BytesIO()
        prs.save(buf)
        self.assertEqual(extract_bytes(buf.getvalue(), "pptx", 1000)["text"], "[第 1 页]\nPrice:\nfree")

    def _xlsx(self, rows_xml, styles=None, shared=None):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
            z.writestr(
                "xl/workbook.xml",
                '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
                'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
                '<sheets><sheet name="表" sheetId="1" r:id="rId1"/></sheets></workbook>',
            )
            z.writestr(
                "xl/_rels/workbook.xml.rels",
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" Type="x" Target="worksheets/sheet1.xml"/></Relationships>',
            )
            if styles:
                z.writestr("xl/styles.xml", styles)
            z.writestr(
                "xl/worksheets/sheet1.xml",
                '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>'
                + rows_xml
                + "</sheetData></worksheet>",
            )
        return buf.getvalue()

    def test_huge_sheet_is_streamed(self):
        row = '<row r="{0}"><c r="A{0}" t="inlineStr"><is><t>第{0}行的数据，有点长有点长有点长</t></is></c></row>'
        raw = self._xlsx("".join(row.format(i) for i in range(1, 600_001)))
        self.assertLess(len(raw), 20_000_000)
        r = extract_bytes(raw, "xlsx", 2000)
        self.assertTrue(r["text"].startswith("[工作表：表]\n第1行的数据"))
        self.assertIn("只读了前面一部分", r["detail"])
        self.assertLessEqual(len(r["text"]), 2000)

    def test_first_row_longer_than_budget(self):
        raw = self._xlsx('<row r="1"><c r="A1" t="inlineStr"><is><t>' + "长" * 2800 + "</t></is></c></row>")
        r = extract_bytes(raw, "xlsx", 2000)
        self.assertTrue(r["text"].startswith("[工作表：表]\n长长长"))
        self.assertLessEqual(len(r["text"]), 2000)
        self.assertIn("只读了前面一部分", r["detail"])

    def test_weird_numbers_and_percent(self):
        styles = (
            '<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
            '<cellXfs><xf numFmtId="0"/><xf numFmtId="9"/><xf numFmtId="14"/></cellXfs></styleSheet>'
        )
        raw = self._xlsx(
            '<row r="1"><c r="A1"><v>inf</v></c><c r="B1"><v>NaN</v></c><c r="C1"><v>1e400</v></c>'
            '<c r="D1" s="1"><v>0.256</v></c><c r="E1" s="2"><v>nan</v></c><c r="F1" s="2"><v>46000</v></c></row>',
            styles=styles,
        )
        self.assertEqual(extract_bytes(raw, "xlsx", 1000)["text"], "[工作表：表]\ninf | nan | inf | 25.6% | nan | 2025-12-09")

    def test_pdf_blank_last_page_is_not_reported_as_unread(self):
        need("pypdf")
        need("reportlab")
        from reportlab.pdfgen import canvas

        buf = io.BytesIO()
        c = canvas.Canvas(buf)
        for text in ("Page one has some text on it.", "Page two has some text too.", None):
            if text:
                c.drawString(72, 750, text)
            c.showPage()
        c.save()
        self.assertEqual(extract_bytes(buf.getvalue(), "pdf", 20000)["detail"], "共 3 页")


class ThirdRoundFixes(unittest.TestCase):
    """第二轮修复后复查发现的问题。"""

    def test_text_box_in_table_cell_is_read_once(self):
        ns = (
            'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"'
        )
        box = "<w:txbxContent><w:p><w:r><w:t>框里</w:t></w:r></w:p></w:txbxContent>"
        cell = (
            "<w:tc><w:p><w:r><w:t>格子</w:t></w:r><w:r><mc:AlternateContent>"
            f"<mc:Choice>{box}</mc:Choice><mc:Fallback>{box}</mc:Fallback></mc:AlternateContent></w:r></w:p></w:tc>"
        )
        xml = (
            f"<w:document {ns}><w:body><w:tbl><w:tr>{cell}"
            "<w:tc><w:p><w:r><w:t>右边</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"
        )
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr("word/document.xml", xml)
        self.assertEqual(extract_bytes(buf.getvalue(), "docx", 1000)["text"], "格子 框里 | 右边")

    def test_wrapped_rows_and_cells(self):
        ns = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"'

        def para(t):
            return f"<w:p><w:r><w:t>{t}</w:t></w:r></w:p>"

        cases = {
            f"<w:tbl><w:tr><w:tc><w:customXml w:element='name'>{para('张三')}</w:customXml></w:tc><w:tc>{para('100')}</w:tc></w:tr></w:tbl>": "张三 | 100",
            f"<w:tbl><w:tr><w:sdt><w:sdtContent><w:tc>{para('张三')}</w:tc></w:sdtContent></w:sdt><w:tc>{para('100')}</w:tc></w:tr></w:tbl>": "张三 | 100",
            f"<w:tbl><w:tr><w:tc>{para('姓名')}</w:tc></w:tr><w:sdt><w:sdtContent><w:tr><w:tc>{para('张三')}</w:tc></w:tr></w:sdtContent></w:sdt></w:tbl>": "姓名\n张三",
            f"<w:customXml w:element='x'>{para('正文')}</w:customXml>": "正文",
        }
        for body, expected in cases.items():
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w") as z:
                z.writestr("word/document.xml", f"<w:document {ns}><w:body>{body}</w:body></w:document>")
            self.assertEqual(extract_bytes(buf.getvalue(), "docx", 1000)["text"], expected)

    def test_readers_say_when_they_cut_the_file(self):
        xlsx = ReviewFixes()._xlsx("".join(f'<row r="{i}"><c r="A{i}" t="inlineStr"><is><t>第{i}行</t></is></c></row>' for i in range(1, 500)))
        self.assertTrue(extract_bytes(xlsx, "xlsx", 200)["truncated"])
        self.assertFalse(extract_bytes(xlsx, "xlsx", 20000)["truncated"])

    def test_corrupt_deflate_stream(self):
        import zlib

        body = "<w:p><w:r><w:t>内容</w:t></w:r></w:p>" * 3000
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
            z.writestr(
                "word/document.xml",
                f'<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>',
            )
        raw = bytearray(buf.getvalue())
        start = 30 + int.from_bytes(raw[26:28], "little") + int.from_bytes(raw[28:30], "little")  # 本地文件头之后就是压缩数据
        for i in range(start + 2, start + 40):
            raw[i] ^= 0x5A
        with self.assertRaises(zlib.error):  # 确认造出来的确实是“解压出错”这种损坏
            zipfile.ZipFile(io.BytesIO(bytes(raw))).read("word/document.xml")
        self.assertEqual(extract_bytes(bytes(raw), "docx", 1000), {"error": "文件损坏了，打不开"})


class Startup(unittest.TestCase):
    def test_office_files_need_no_extra_library(self):
        """Office 文件只用标准库读，PDF 只用 pypdf：子进程启动时按这个决定先导入什么，多导入的话每读一个文件都要多等。
        在另一个进程里看，免得别的测试已经导入过。"""
        import subprocess
        import sys

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as z:
            z.writestr(
                "word/document.xml",
                '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
                "<w:body><w:p><w:r><w:t>内容</w:t></w:r></w:p></w:body></w:document>",
            )
        samples = [
            ("docx", buf.getvalue()),
            ("xlsx", ReviewFixes()._xlsx('<row r="1"><c r="A1" t="inlineStr"><is><t>内容</t></is></c></row>')),
            ("pptx", buf.getvalue()),  # 不是真的 PPT：读法走一遍就行
            ("pdf", b"%PDF-1.4 junk" * 20),
        ]
        code = (
            "import json, sys\n"
            "from dsbot import files\n"
            "def loaded():\n"
            "    return {m.split('.')[0] for m in sys.modules} & {'pypdf', 'PIL', 'cryptography', 'charset_normalizer'}\n"
            "out = {}\n"
            "for kind, raw in json.loads(sys.stdin.read()):\n"
            "    before = loaded()\n"
            "    files.extract_bytes(bytes.fromhex(raw), kind, 1000)\n"
            "    out[kind] = sorted(loaded() - before - {'cryptography', 'PIL'})\n"  # pypdf 自己要用的，装了才会导入
            "print(json.dumps(out))\n"
        )
        env = {**os.environ, "PYTHONPATH": os.pathsep.join(p for p in sys.path if p), "PYTHONIOENCODING": "utf-8"}
        done = subprocess.run(
            [sys.executable, "-c", code],
            input=json.dumps([(kind, raw.hex()) for kind, raw in samples]).encode(),
            capture_output=True,
            env=env,
            timeout=120,
        )
        self.assertEqual(done.returncode, 0, done.stderr.decode("utf-8", "replace")[-500:])
        self.assertEqual(json.loads(done.stdout.decode()), {"docx": [], "xlsx": [], "pptx": [], "pdf": ["pypdf"]})


if __name__ == "__main__":
    unittest.main()
