"""读 PDF 和 Office 文档的单次子进程。先限制资源，再从管道接收附件。"""

import json
import os
import sys


def restrict():
    if os.name != "posix":
        return {}
    # 主程序以 root 运行时，会把这里换成 nobody 用户再启动
    if os.geteuid() == 0:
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


def main():
    limits = restrict()
    sys.path.insert(0, os.getcwd())
    from dsbot import files

    line = sys.stdin.buffer.readline(32769)
    if len(line) > 32768 or not line.endswith(b"\n"):
        raise ValueError("worker header")
    args = json.loads(line)
    if args["op"] == "file":
        files.parse_stdin(args["kind"], args["max_chars"])
        return
    # probe：看看身份、上限，库读不读得到
    import pypdf  # noqa: F401

    limits["isolated"] = bool(sys.flags.isolated)
    limits["clean_env"] = not {"DISCORD_TOKEN", "DEEPSEEK_API_KEY", "PYTHONPATH"}.intersection(os.environ)
    sys.stdout.buffer.write(files.CHILD_READY + json.dumps(limits).encode("ascii"))


main()
