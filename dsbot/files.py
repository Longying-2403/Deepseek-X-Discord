"""读出 PDF、Word、Excel、PowerPoint 里的文字。文本、图片和扫描件由 Rust 主程序自己读（rust/src/files）。

DeepSeek 的接口只收图片，文档要先在这边转成文字。

每个文件开一个子进程来解析，由主程序启动（rust/src/files/worker.py）：以 nobody 用户运行，限内存、限 CPU，
超时就杀掉。坏文件或恶意文件最多让这一次读取失败，也读不到 bot 的密钥。
"""

from __future__ import annotations

import io
import json
import logging
import math
import posixpath
import re
import sys
import zipfile
import zlib
from datetime import datetime, timedelta
from typing import Any, Iterator
from xml.etree import ElementTree as ET

from .textutil import clean_text

log = logging.getLogger(__name__)

MAX_XML_BYTES = 25 * 1024 * 1024  # Word / PPT 里单个 XML 解压后的上限（防 zip 炸弹）
MAX_SHEET_BYTES = 400 * 1024 * 1024  # Excel 工作表是边解压边解析、读够就停的，上限可以大一些
MAX_SHARED_STRINGS = 300_000
MAX_PDF_PAGES = 300
MAX_SHEETS = 10
MAX_COLUMNS = 50
OLE_MAGIC = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"  # 设了密码的 Office 文件、老格式 .doc/.xls/.ppt

class TooLarge(Exception):
    pass


def tidy(text: str) -> str:
    """统一换行、去掉行尾空白、合并多余空行。全是线性操作（用正则去行尾空白，碰上一长串空格会很慢）。"""
    text = clean_text(text).replace("\r\n", "\n").replace("\r", "\n").replace("\x00", "")
    text = "\n".join(line.rstrip(" \t") for line in text.split("\n"))
    text = re.sub(r"\n{3,}", "\n\n", text)
    return text.strip()


def cut(text: str, max_chars: int) -> tuple[str, bool]:
    """截到 max_chars，尽量截在换行处。"""
    if len(text) <= max_chars:
        return text, False
    head = text[:max_chars]
    newline = head.rfind("\n")
    if newline > max_chars * 0.9:
        head = head[:newline]
    return head.rstrip(), True


# ---------------------------------------------------------------------------
# PDF（pypdf）
# ---------------------------------------------------------------------------


def _pdf(raw: bytes, max_chars: int) -> dict[str, Any]:
    try:
        from pypdf import PdfReader
    except ImportError:
        return {"error": "bot 这边没装好 pypdf，暂时读不了 PDF", "transient": True}

    reader = PdfReader(io.BytesIO(raw))
    if reader.is_encrypted:
        # 很多 PDF 只限制了打印/复制，没有打开密码，用空密码就能解开
        try:
            unlocked = reader.decrypt("")
        except Exception as exc:
            if type(exc).__name__ == "DependencyError":
                return {"error": "加密的 PDF，bot 少装了解密组件（pypdf[crypto]）"}
            unlocked = 0
        if not unlocked:
            return {"error": "PDF 有打开密码，读不了"}

    total = len(reader.pages)
    if not total:
        return {"error": "是空的 PDF"}
    parts: list[str] = []
    used = 0
    real_chars = 0
    done = 0
    for index in range(min(total, MAX_PDF_PAGES)):
        if used >= max_chars:
            break
        done = index + 1
        try:
            page_text = tidy(reader.pages[index].extract_text() or "")
        except Exception:
            page_text = ""
        if page_text:
            block = f"[第 {index + 1} 页]\n{page_text}"
            parts.append(block)
            used += len(block) + 2
            real_chars += len(re.sub(r"\s", "", page_text))

    body, truncated = cut("\n\n".join(parts), max_chars)
    detail = f"共 {total} 页"
    if body and truncated:
        pages = re.findall(r"^\[第 (\d+) 页\]$", body, re.M)
        detail += f"，文字只读到第 {pages[-1] if pages else 1} 页"
    elif body and done < total:
        detail += f"，文字只读到第 {done} 页"
    result = {"kind": "PDF", "text": body, "detail": detail, "truncated": truncated or done < total}
    if real_chars < 20 * max(1, min(done, 3)):
        # 文字很少：多半是扫描件或照片做成的 PDF，由主程序附上前几页的图
        result["scan"] = True
    return result


# ---------------------------------------------------------------------------
# Office（docx / xlsx / pptx 都是 zip + XML，用标准库直接读）
# ---------------------------------------------------------------------------

W = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
S = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"
P = "{http://schemas.openxmlformats.org/presentationml/2006/main}"
A = "{http://schemas.openxmlformats.org/drawingml/2006/main}"
R = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
PKG = "{http://schemas.openxmlformats.org/package/2006/relationships}"
MC = "{http://schemas.openxmlformats.org/markup-compatibility/2006}"


def _xml(z: zipfile.ZipFile, name: str) -> ET.Element | None:
    try:
        info = z.getinfo(name)
    except KeyError:
        return None
    if info.file_size > MAX_XML_BYTES:
        raise TooLarge(name)
    return ET.fromstring(z.read(info))


def _part_path(base_dir: str, target: str) -> str:
    if target.startswith("/"):
        return posixpath.normpath(target.lstrip("/"))
    return posixpath.normpath(posixpath.join(base_dir, target))


def _rels(z: zipfile.ZipFile, rels_path: str, base_dir: str) -> dict[str, str]:
    root = _xml(z, rels_path)
    if root is None:
        return {}
    out = {}
    for rel in root.iter(PKG + "Relationship"):
        target = rel.get("Target") or ""
        if rel.get("TargetMode") == "External" or not target:
            continue
        out[rel.get("Id") or ""] = _part_path(base_dir, target)
    return out


def _main_part(z: zipfile.ZipFile, default: str) -> str:
    """文档主体一般在固定位置，个别软件会放在别处（比如 word/document2.xml），以 _rels/.rels 为准。"""
    try:
        root = _xml(z, "_rels/.rels")
    except (ET.ParseError, TooLarge):
        return default
    if root is not None:
        for rel in root.iter(PKG + "Relationship"):
            target = rel.get("Target") or ""
            if (rel.get("Type") or "").endswith("/officeDocument") and target:
                return _part_path("", target)
    return default


def _docx_para(p: ET.Element) -> list[str]:
    """一个段落 → [段落文字, 段落里文本框的各行…]。"""
    out: list[str] = []
    extra: list[str] = []

    def walk(node: ET.Element) -> None:
        for child in node:
            tag = child.tag
            if tag == MC + "Fallback":
                continue  # 文本框等内容在 Choice 和 Fallback 里各存一份，只读一份
            if tag == W + "t":
                out.append(child.text or "")
            elif tag == W + "tab":
                out.append("\t")
            elif tag in (W + "br", W + "cr"):
                out.append("\n")
            elif tag == W + "txbxContent":
                _docx_block(child, extra)  # 文本框里的段落单独成行
            else:
                walk(child)

    walk(p)
    text = "".join(out)
    ppr = p.find(W + "pPr")
    if text.strip() and ppr is not None:
        style_node = ppr.find(W + "pStyle")
        style = ((style_node.get(W + "val") if style_node is not None else "") or "").lower()
        if style.startswith(("heading", "title")):
            text = "## " + text  # 标题
        elif ppr.find(W + "numPr") is not None or "list" in style:
            text = "• " + text  # 列表项
    return [text] + extra


def _wrapped(child: ET.Element) -> ET.Element | None:
    """内容控件（sdt）、customXml、兼容性包装：返回里面真正的内容。"""
    if child.tag == W + "sdt":
        return child.find(W + "sdtContent")
    if child.tag == W + "customXml":
        return child
    if child.tag == MC + "AlternateContent":
        return child.find(MC + "Choice")  # Fallback 是同一份内容，只读一份
    return None


def _children(container: ET.Element, tag: str) -> Iterator[ET.Element]:
    """容器里的某种元素（表格的行、行里的单元格），穿过各种包装。"""
    for child in container:
        if child.tag == tag:
            yield child
        else:
            inner = _wrapped(child)
            if inner is not None:
                yield from _children(inner, tag)


def _docx_block(container: ET.Element, lines: list[str]) -> None:
    for child in container:
        if child.tag == W + "p":
            lines += _docx_para(child)
        elif child.tag == W + "tbl":
            for row in _children(child, W + "tr"):
                cells = []
                for cell in _children(row, W + "tc"):
                    cell_lines: list[str] = []
                    _docx_block(cell, cell_lines)  # 只走直接子元素，文本框不会被读好几遍
                    cells.append(" ".join(x.strip() for x in cell_lines if x.strip()))
                if any(cells):
                    lines.append(" | ".join(cells))
            lines.append("")
        else:
            inner = _wrapped(child)
            if inner is not None:
                _docx_block(inner, lines)


def _docx(raw: bytes, max_chars: int) -> dict[str, Any]:
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        root = _xml(z, _main_part(z, "word/document.xml"))
    body = root.find(W + "body") if root is not None else None
    if body is None:
        return {"error": "不是有效的 Word 文件"}
    lines: list[str] = []
    _docx_block(body, lines)
    text = tidy("\n".join(lines))
    if not text:
        return {"kind": "Word 文档", "detail": "里面没有文字（可能只有图片）"}
    out, truncated = cut(text, max_chars)
    detail = f"只读了前 {len(out)} 字（全文约 {len(text)} 字）" if truncated else ""
    return {"kind": "Word 文档", "text": out, "detail": detail, "truncated": truncated}


def _pptx_slides(z: zipfile.ZipFile) -> list[str]:
    try:
        pres = _xml(z, "ppt/presentation.xml")
        targets = _rels(z, "ppt/_rels/presentation.xml.rels", "ppt")
        if pres is not None:
            names = [targets.get(s.get(R + "id") or "") for s in pres.iter(P + "sldId")]
            names = [n for n in names if n]
            if names:
                return names
    except ET.ParseError:
        pass
    found = [n for n in z.namelist() if re.fullmatch(r"ppt/slides/slide\d+\.xml", n)]
    return sorted(found, key=lambda n: int(re.findall(r"\d+", n)[-1]))


def _pptx_para(p: ET.Element) -> str:
    out = []
    for child in p:
        if child.tag in (A + "r", A + "fld"):
            t = child.find(A + "t")
            out.append((t.text or "") if t is not None else "")
        elif child.tag == A + "br":
            out.append("\n")  # 段落里的软换行
    return "".join(out).strip()


def _pptx(raw: bytes, max_chars: int) -> dict[str, Any]:
    parts: list[str] = []
    used = 0
    done = 0
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        slides = _pptx_slides(z)
        for number, name in enumerate(slides, 1):
            if used >= max_chars:
                break
            done = number
            root = _xml(z, name)
            if root is None:
                continue
            paras = [t for t in (_pptx_para(p) for p in root.iter(A + "p")) if t]
            if paras:
                block = f"[第 {number} 页]\n" + "\n".join(paras)
                parts.append(block)
                used += len(block) + 2
    if not slides:
        return {"error": "不是有效的 PPT 文件"}
    if not parts:
        return {"kind": "PPT", "detail": f"共 {len(slides)} 页，里面没有文字（可能只有图片）"}
    body, truncated = cut(tidy("\n\n".join(parts)), max_chars)
    detail = f"共 {len(slides)} 页"
    if truncated:
        pages = re.findall(r"^\[第 (\d+) 页\]$", body, re.M)
        detail += f"，只读到第 {pages[-1] if pages else 1} 页"
    elif done < len(slides):
        detail += f"，只读到第 {done} 页"
    return {"kind": "PPT", "text": body, "detail": detail, "truncated": truncated or done < len(slides)}


_BUILTIN_DATE_FORMATS = set(range(14, 23)) | set(range(27, 37)) | {45, 46, 47} | set(range(50, 59))
_BUILTIN_PERCENT_FORMATS = {9, 10}


def _format_kind(code: str) -> str | None:
    code = re.sub(r'"[^"]*"|\[[^\]]*\]|\\.', "", code)  # 去掉引号里的文字、[颜色]、转义字符
    if "%" in code:
        return "percent"
    if re.search(r"[yYdD]|[hH].*[mM]|[mM].*[sS]", code):
        return "date"
    return None


def _cell_styles(z: zipfile.ZipFile) -> dict[int, str]:
    """单元格样式编号 → "date" / "percent"。"""
    root = _xml(z, "xl/styles.xml")
    if root is None:
        return {}
    custom = {}
    for fmt in root.iter(S + "numFmt"):
        try:
            custom[int(fmt.get("numFmtId") or "")] = fmt.get("formatCode") or ""
        except ValueError:
            continue
    xfs = root.find(S + "cellXfs")
    out = {}
    for index, xf in enumerate(xfs.findall(S + "xf") if xfs is not None else []):
        try:
            fmt_id = int(xf.get("numFmtId") or "0")
        except ValueError:
            continue
        if fmt_id in _BUILTIN_DATE_FORMATS:
            out[index] = "date"
        elif fmt_id in _BUILTIN_PERCENT_FORMATS:
            out[index] = "percent"
        elif fmt_id in custom:
            kind = _format_kind(custom[fmt_id])
            if kind:
                out[index] = kind
    return out


def _number(value: float) -> str:
    if not math.isfinite(value):
        return str(value)
    if value == int(value) and abs(value) < 1e15:
        return str(int(value))
    return f"{value:.10g}"


def _excel_date(serial: float, date1904: bool) -> str:
    base = datetime(1904, 1, 1) if date1904 else datetime(1899, 12, 30)
    try:
        moment = base + timedelta(days=serial)
    except (OverflowError, ValueError):
        return _number(serial)
    if serial < 1:
        return moment.strftime("%H:%M")
    if serial == int(serial):
        return moment.date().isoformat()
    return moment.strftime("%Y-%m-%d %H:%M")


def _si_text(si: ET.Element) -> str:
    parts = []
    for child in si:
        if child.tag == S + "t":
            parts.append(child.text or "")
        elif child.tag == S + "r":
            t = child.find(S + "t")
            parts.append((t.text or "") if t is not None else "")
    return "".join(parts)  # rPh（注音）不要


def _column(ref: str | None) -> int | None:
    if not ref:
        return None
    letters = re.match(r"[A-Z]+", ref.upper())
    if not letters:
        return None
    index = 0
    for ch in letters.group(0):
        index = index * 26 + (ord(ch) - 64)
    return index - 1


def _column_name(index: int) -> str:
    name = ""
    index += 1
    while index:
        index, rest = divmod(index - 1, 26)
        name = chr(65 + rest) + name
    return name


def _row_line(cells: dict[int, str], row_number: str) -> str:
    """一行表格转成文字。中间空格太多的稀疏行改成「Z6=值」，免得一长串空列。"""
    filled = [(i, v.replace("\n", " ")) for i, v in sorted(cells.items()) if v]
    width = max(cells) + 1
    if width - len(filled) > 8 and width - len(filled) > 2 * len(filled):
        return "; ".join(f"{_column_name(i)}{row_number}={v}" for i, v in filled)
    values = [cells.get(i, "").replace("\n", " ") for i in range(width)]
    while values and not values[-1]:
        values.pop()
    return " | ".join(values)


def _cell(c: ET.Element, shared: list[str], styles: dict[int, str], date1904: bool) -> str:
    kind = c.get("t")
    v = c.find(S + "v")
    text = v.text if v is not None and v.text is not None else ""
    if kind == "s":
        try:
            return shared[int(text)]
        except (ValueError, IndexError):
            return ""
    if kind == "inlineStr":
        node = c.find(S + "is")
        return _si_text(node) if node is not None else ""
    if kind == "b":
        return "TRUE" if text == "1" else "FALSE"
    if kind in ("str", "e", "d") or not text:
        return text
    try:
        value = float(text)
    except ValueError:
        return text
    try:
        style = styles.get(int(c.get("s") or "0"))
    except ValueError:
        style = None
    if style == "date" and math.isfinite(value):
        return _excel_date(value, date1904)
    if style == "percent" and math.isfinite(value):
        return _number(value * 100) + "%"
    return _number(value)


def _shared_strings(z: zipfile.ZipFile) -> list[str]:
    try:
        info = z.getinfo("xl/sharedStrings.xml")
    except KeyError:
        return []
    if info.file_size > MAX_SHEET_BYTES:
        raise TooLarge(info.filename)
    out: list[str] = []
    with z.open(info) as fh:
        for _, elem in ET.iterparse(fh, events=("end",)):
            if elem.tag == S + "si":
                out.append(_si_text(elem))
                elem.clear()
                if len(out) >= MAX_SHARED_STRINGS:
                    break  # 前面几行用到的字符串都排在前面，够用了
    return out


def _sheet_rows(z: zipfile.ZipFile, path: str) -> Iterator[ET.Element]:
    """边解压边解析工作表，一行一行给出来；读够了调用方就停，大表也不用整个读进内存。"""
    try:
        info = z.getinfo(path)
    except KeyError:
        return
    if info.file_size > MAX_SHEET_BYTES:
        raise TooLarge(path)
    with z.open(info) as fh:
        for _, elem in ET.iterparse(fh, events=("end",)):
            if elem.tag == S + "row":
                yield elem
                elem.clear()


def _xlsx(raw: bytes, max_chars: int) -> dict[str, Any]:
    parts: list[str] = []
    used = 0
    truncated = False
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        workbook_path = _main_part(z, "xl/workbook.xml")
        workbook = _xml(z, workbook_path)
        if workbook is None:
            return {"error": "不是有效的 Excel 文件"}
        base = posixpath.dirname(workbook_path)
        pr = workbook.find(S + "workbookPr")
        date1904 = pr is not None and (pr.get("date1904") or "").lower() in ("1", "true")
        rels_path = posixpath.join(base, "_rels", posixpath.basename(workbook_path) + ".rels")
        targets = _rels(z, rels_path, base)
        sheets = [(s.get("name") or "?", targets.get(s.get(R + "id") or "")) for s in workbook.iter(S + "sheet")]
        sheets = [(name, path) for name, path in sheets if path]
        shared = _shared_strings(z)
        styles = _cell_styles(z)

        for name, path in sheets[:MAX_SHEETS]:
            header = f"[工作表：{name}]"
            budget = max_chars - used - len(header) - 1
            if budget < 20:
                truncated = True
                break
            rows: list[str] = []
            for row_index, row in enumerate(_sheet_rows(z, path), 1):
                number = row.get("r") or str(row_index)
                cells: dict[int, str] = {}
                for c in row.findall(S + "c"):
                    col = _column(c.get("r"))
                    col = len(cells) if col is None else col
                    if col < MAX_COLUMNS:
                        cells[col] = _cell(c, shared, styles, date1904)
                if not any(cells.values()):
                    continue
                line = _row_line(cells, number)
                if len(line) + 1 > budget:
                    if not rows and not parts:
                        rows.append(line[:budget])  # 第一行就超长：截断，总比说“表是空的”强
                    truncated = True
                    break
                rows.append(line)
                budget -= len(line) + 1
            if rows:
                block = header + "\n" + "\n".join(rows)
                parts.append(block)
                used += len(block) + 2
            if truncated:
                break
    if not parts:
        return {"kind": "Excel 表格", "detail": f"共 {len(sheets)} 个工作表，都是空的"}
    truncated = truncated or len(sheets) > MAX_SHEETS
    detail = f"共 {len(sheets)} 个工作表" + ("，太长了，只读了前面一部分" if truncated else "")
    return {"kind": "Excel 表格", "text": tidy("\n\n".join(parts)), "detail": detail, "truncated": truncated}


# ---------------------------------------------------------------------------
# 入口
# ---------------------------------------------------------------------------


def _clean_result(result: dict[str, Any]) -> dict[str, Any]:
    for key in ("kind", "text", "detail", "error"):
        if isinstance(result.get(key), str):
            result[key] = clean_text(result[key])
    return result


def extract_bytes(raw: bytes, kind: str, max_chars: int) -> dict[str, Any]:
    """纯函数：把文件内容转成文字。kind 是 pdf / docx / xlsx / pptx。返回可以转成 FileText 的 dict。"""
    if kind != "pdf" and raw.startswith(OLE_MAGIC):
        return {"error": "这个 Office 文件设了密码（或者其实是老格式），读不了"}
    readers = {"pdf": _pdf, "docx": _docx, "xlsx": _xlsx, "pptx": _pptx}
    try:
        return _clean_result(readers[kind](raw, max_chars))
    except MemoryError:
        return {"error": "文件太复杂，读的时候内存不够"}
    except TooLarge:
        return {"error": "文件里的内容太大了，读不了"}
    except (zipfile.BadZipFile, zlib.error, EOFError):
        return {"error": "文件损坏了，打不开"}
    except Exception as exc:
        name = type(exc).__name__
        if name in ("PdfReadError", "PdfStreamError", "EmptyFileError"):
            return {"error": "PDF 损坏了，打不开"}
        if isinstance(exc, (ET.ParseError, ValueError, KeyError)):
            return {"error": "文件损坏了或者格式不对，打不开"}
        return {"error": f"解析失败（{name}）"}


CHILD_READY = b"dsbot-child-ready\n"  # 管道协议固定用 LF，包括 Windows


class _CappedStderr(io.TextIOBase):
    """pypdf 遇到坏文件会刷大量警告；子进程只留开头一点，免得主程序攒一大堆。"""

    def __init__(self, inner: Any, limit: int = 20_000):
        self.inner = inner
        self.left = limit

    def write(self, text: str) -> int:
        if self.left > 0:
            chunk = text[: self.left]
            self.left -= len(chunk)
            self.inner.write(chunk)
        return len(text)

    def flush(self) -> None:
        self.inner.flush()


def parse_stdin(kind: str, max_chars: int) -> None:
    """子进程的主体：导入要用的库，报一声准备好了，再从标准输入读文件，把结果写到标准输出。"""
    import importlib.util
    import warnings

    sys.stderr = _CappedStderr(sys.stderr)
    warnings.simplefilter("ignore")
    logging.getLogger("pypdf").setLevel(logging.ERROR)
    # 只有 PDF 要用别的库，Office 文件用标准库读：少等一百多毫秒（NAS 上实测）
    if kind == "pdf" and importlib.util.find_spec("pypdf") is not None:
        importlib.import_module("pypdf")  # 导入不了（比如没权限读）就在这里失败，不会打印下面这行
    output = sys.stdout.buffer
    output.write(CHILD_READY)  # 启动好了；文件内容到这之后才读
    output.flush()
    try:
        result = extract_bytes(sys.stdin.buffer.read(), kind, max_chars)
    except MemoryError:
        result = {"error": "文件太复杂，读的时候内存不够"}
    except Exception as exc:
        result = {"error": f"解析失败（{type(exc).__name__}）"}
    output.write(json.dumps(result).encode("ascii"))
    output.flush()
