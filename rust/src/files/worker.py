"""Rust 端的单次解析子进程。先降权、限制资源，再从管道接收附件。"""

import json
import os
import sys


def restrict():
    if os.name != "posix":
        return {}
    if os.geteuid() == 0:
        os.setgroups([])
        os.setgid(65534)
        os.setuid(65534)
        if os.geteuid() != 65534 or os.getegid() != 65534 or os.getgroups():
            raise PermissionError("worker identity")
    import resource

    limits = {}
    for name, key, cap in (
        ("memory_bytes", resource.RLIMIT_AS, 1024**3),
        ("cpu_seconds", resource.RLIMIT_CPU, 60),
        ("core_bytes", resource.RLIMIT_CORE, 0),
    ):
        # 不提高宿主已经设置的上限。限制设置失败时直接结束，绝不以更高权限重试。
        soft, hard = resource.getrlimit(key)
        cap = min([cap] + [v for v in (soft, hard) if v != resource.RLIM_INFINITY])
        resource.setrlimit(key, (cap, cap))
        limits[name] = resource.getrlimit(key)[0]
    return dict(limits, uid=os.geteuid(), gid=os.getegid(), groups=os.getgroups())


def image(args, images):
    raw = sys.stdin.buffer.read(images.MAX_RAW_BYTES + 1)
    if not raw or len(raw) > images.MAX_RAW_BYTES:
        return
    op = args["op"]
    limit = int(args.get("max_bytes", 0))
    side = int(args.get("side", 0))
    cap = images.MAX_PIXELS
    if op == "picture":
        cap = images.FULL_DECODE_MAX_PIXELS
        pixels = images.pixel_count(raw)
        if pixels is None or pixels > cap or images.is_animated(raw):
            return
    uri = ""
    if op in ("image", "picture"):
        uri = images.to_data_uri(raw, side, max_pixels=cap)
        if not uri:
            return
    mime, data = "", b""
    if op in ("upload", "picture"):
        result = images.upload_ready(raw, limit, max_pixels=cap)
        if result is None:
            return
        data, mime = result
    # 数据可能包含换行，因此只有第一行是元数据。图片二进制原样传回，避免再次 base64 编码。
    sys.stdout.buffer.write(json.dumps({"mime": mime, "uri": uri}).encode("ascii") + b"\n" + data)


def main():
    limits = restrict()
    sys.path.insert(0, os.getcwd())
    from dsbot import files

    line = sys.stdin.buffer.readline(32769)
    if len(line) > 32768 or not line.endswith(b"\n"):
        raise ValueError("worker header")
    args = json.loads(line)
    op = args["op"]
    if op == "file":
        # 沿用原解析器的 ready 握手、按需预加载以及各格式各自的上限。
        kind = files.classify(args["filename"], args["content_type"])[0]
        sys.argv = ["dsbot.files", files._child_args(
            kind, filename=args["filename"], content_type=args["content_type"], max_chars=args["max_chars"]
        )]
        files._child_main()
        return
    from dsbot import images
    from PIL import Image  # noqa: F401

    if op == "probe":
        import charset_normalizer  # noqa: F401
        import pypdf  # noqa: F401

        limits["isolated"] = bool(sys.flags.isolated)
        limits["clean_env"] = not {"DISCORD_TOKEN", "DEEPSEEK_API_KEY", "PYTHONPATH"}.intersection(os.environ)
        sys.stdout.buffer.write(files.CHILD_READY + json.dumps(limits).encode("ascii"))
        return
    sys.stdout.buffer.write(files.CHILD_READY)
    sys.stdout.buffer.flush()
    image(args, images)


main()
