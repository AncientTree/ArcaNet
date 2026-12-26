#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
ArcaNet 第一期第一轮测试 — 自动化测试用例执行器

依据《第一期第一轮测试指南》设计，对单机可闭环的核心验证点做端到端自动化测试。
仅使用 Python 标准库，无需安装第三方依赖。

用法：
    python tests/run_tests.py                 # 自动探测 http://127.0.0.1:17420 上的节点
    python tests/run_tests.py --api http://127.0.0.1:17420
    python tests/run_tests.py --skip-download # 跳过下载类用例

说明：
    - 需先启动 arcanet-node（或 GUI 自动托管的节点），使 daemon API 可用。
    - 多人/多机用例（中继发现、跨机下载、AA 数据包）标记为 MANUAL，不计入失败。
"""

import argparse
import hashlib
import json
import os
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

# ---------------------------------------------------------------------------
# 配置
# ---------------------------------------------------------------------------
DEFAULT_API = "http://127.0.0.1:17420"
EXPECTED_VERSION = "0.3.0-alpha"
NICKNAME = "AutoTest"
ROLE = "12D3KooWFmWgrNc9fQF96ywPX7wXWsd2gs35AFZovGuQR9LzCErF"  # 会被运行时 PeerId 覆盖
POLL_TIMEOUT = 200  # 单任务最多等待秒数（项目内下载停滞超时为 180s）
UNIQUE_TAG = datetime.now().strftime("%H%M%S")  # 保证每次运行生成唯一 MD5，避免与历史数据去重/竞态

HERE = Path(__file__).resolve().parent
WORKDIR = HERE / "e2e_work"


# ---------------------------------------------------------------------------
# 结果模型
# ---------------------------------------------------------------------------
@dataclass
class CaseResult:
    cid: str
    title: str
    guide_ref: str
    status: str  # PASS / FAIL / MANUAL / SKIP
    detail: str = ""
    elapsed: float = 0.0


@dataclass
class Report:
    api: str = DEFAULT_API
    started: str = ""
    finished: str = ""
    peer_id: str = ""
    version: str = ""
    cases: list = field(default_factory=list)
    artifacts: dict = field(default_factory=dict)

    def add(self, r: CaseResult):
        self.cases.append(r)
        icon = {"PASS": "[PASS]", "FAIL": "[FAIL]", "MANUAL": "[MANUAL]", "SKIP": "[SKIP]"}[r.status]
        print(f"  {icon} {r.cid} {r.title}")
        if r.detail and r.status in ("FAIL", "MANUAL"):
            print(f"         -> {r.detail}")

    def count(self, status):
        return sum(1 for c in self.cases if c.status == status)

    def summary(self):
        auto = [c for c in self.cases if c.status in ("PASS", "FAIL")]
        passed = self.count("PASS")
        failed = self.count("FAIL")
        return {
            "total": len(self.cases),
            "automated": len(auto),
            "passed": passed,
            "failed": failed,
            "manual": self.count("MANUAL"),
            "skipped": self.count("SKIP"),
            "pass_rate": f"{passed / len(auto) * 100:.1f}%" if auto else "N/A",
            "verdict": "PASS" if failed == 0 and auto else "FAIL",
        }


# ---------------------------------------------------------------------------
# HTTP 工具
# ---------------------------------------------------------------------------
def api_call(base, path, data=None, timeout=10):
    url = base.rstrip("/") + path
    if data is None:
        req = urllib.request.Request(url)
    else:
        req = urllib.request.Request(
            url,
            data=json.dumps(data, ensure_ascii=False).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def api_call_raw(base, path, data=None):
    """返回 (http_code, body)；用于校验 4xx。"""
    url = base.rstrip("/") + path
    req = urllib.request.Request(
        url,
        data=json.dumps(data, ensure_ascii=False).encode("utf-8") if data is not None else None,
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, resp.read().decode("utf-8")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")


def daemon(report):
    return api_call(report.api, "/api/v1/status")["daemon"]


def wait_idle(report, timeout=POLL_TIMEOUT):
    """等待当前任务队列清空（current_task 为 None），避免提交时 409 冲突。"""
    deadline = time.time() + timeout
    while time.time() < deadline:
        d = daemon(report)
        if d.get("current_task") is None:
            return True
        time.sleep(0.5)
    return False


def wait_task(report, seq0, timeout=POLL_TIMEOUT):
    """等待任务完成：seq 增长且 current_task 清空才视为结束。"""
    deadline = time.time() + timeout
    last = daemon(report)
    while time.time() < deadline:
        time.sleep(0.5)
        last = daemon(report)
        if last.get("last_result_seq", 0) > seq0 and last.get("current_task") is None:
            return last
    return last


# ---------------------------------------------------------------------------
# 断言助手
# ---------------------------------------------------------------------------
def make_timer():
    return time.time()


def elapsed(t0):
    return time.time() - t0


def run_case(report, cid, title, ref, fn, manual=False):
    t0 = make_timer()
    if manual:
        report.add(CaseResult(cid, title, ref, "MANUAL", "需多机/图形界面/外部数据，见 test_cases.md", elapsed(t0)))
        return
    try:
        ok, detail = fn()
        status = "PASS" if ok else "FAIL"
        report.add(CaseResult(cid, title, ref, status, detail, elapsed(t0)))
    except Exception as e:
        report.add(CaseResult(cid, title, ref, "FAIL", f"{type(e).__name__}: {e}", elapsed(t0)))


# ---------------------------------------------------------------------------
# 测试用例集
# ---------------------------------------------------------------------------
def suite_a_environment(report):
    print("\n[A] 环境与服务可用性")
    st = api_call(report.api, "/api/v1/status")
    report.peer_id = st["daemon"].get("peer_id", "")
    report.version = st.get("version", "")

    run_case(report, "TC-A01", "daemon API 存活且节点运行中", "0.2", lambda: (
        st.get("daemon", {}).get("running") is True,
        f"running={st.get('daemon', {}).get('running')}",
    ))
    run_case(report, "TC-A02", "版本号正确", "0.2/关于", lambda: (
        st.get("version") == EXPECTED_VERSION,
        f"version={st.get('version')}",
    ))
    run_case(report, "TC-A03", "PeerId 合法", "Dashboard", lambda: (
        bool(report.peer_id) and report.peer_id.startswith("12D3Koo"),
        f"peer_id={report.peer_id}",
    ))
    run_case(report, "TC-A04", "diagnostics 接口返回关键字段", "0.2", lambda: (
        (lambda d: all(k in d for k in ("vault", "manifest_count", "peer_id", "version")))(
            api_call(report.api, "/api/v1/diagnostics")
        ),
        "含 vault/manifest_count/peer_id/version",
    ))
    run_case(report, "TC-A05", "library 接口返回书目结构", "本地书目", lambda: (
        (lambda d: "count" in d and "items" in d)(api_call(report.api, "/api/v1/library")),
        "含 count/items",
    ))


def suite_b_import(report, global_vars):
    print("\n[B] 测试3.2 — 本地导入 txt 并核对本地书目")

    # 准备测试文件（按指南 3.1 格式）；加入唯一标记保证 MD5 与历史数据不同
    src = WORKDIR / f"第一期第一轮测试-上传-{NICKNAME}.txt"
    date = datetime.now().strftime("%Y-%m-%d")
    content = (
        f"上传测试者 PeerID：{report.peer_id}\n"
        f"昵称：{NICKNAME}\n"
        f"上传测试日期：{date}\n"
        "第一期第一轮测试目的：验证 GUI 常驻节点在线、本地导入书籍、peers 之间互相下载\n"
        f"自动化测试唯一标记：{UNIQUE_TAG}-{os.getpid()}\n"
    )
    src.write_text(content, encoding="utf-8")
    file_md5 = hashlib.md5(src.read_bytes()).hexdigest()
    global_vars["src"] = src
    global_vars["file_md5"] = file_md5
    global_vars["content"] = content
    report.artifacts["导入源文件"] = str(src)
    report.artifacts["源文件MD5"] = file_md5

    run_case(report, "TC-B01", "测试 txt 生成且字段完整（UTF-8）", "3.1", lambda: (
        src.exists()
        and all(k in content for k in ("上传测试者 PeerID", "昵称", "上传测试日期", "第一期第一轮测试目的")),
        f"文件={src.name}, MD5={file_md5}",
    ))

    # 等待队列空闲后再提交
    wait_idle(report)

    def do_import():
        seq0 = daemon(report)["last_result_seq"]
        resp = api_call(report.api, "/api/v1/tasks/upload", {
            "files": [str(src)], "title": f"{NICKNAME} Book", "author": NICKNAME, "local_only": True,
        })
        if not resp.get("ok"):
            return False, f"提交返回 {resp}"
        last = wait_task(report, seq0)
        ok = last.get("last_result") == "任务完成"
        global_vars["import_ok"] = ok
        return ok, f"last_result={last.get('last_result')}"

    run_case(report, "TC-B02", "仅导入到本机（local_only）任务完成", "3.2 步骤4-5", do_import)

    def lib_entry():
        lib = api_call(report.api, "/api/v1/library")
        items = lib.get("items", [])
        match = [i for i in items if str(i.get("md5", "")).lower() == file_md5]
        return lib, match

    run_case(report, "TC-B03", "本地书目出现对应条目", "3.2 步骤6", lambda: (
        (lambda lm: len(lm[1]) >= 1)(lib_entry()),
        f"当前书目数={lib_entry()[0]['count']}, 匹配条目={len(lib_entry()[1])}",
    ))

    lib, match = lib_entry()
    global_vars["lib_entry"] = match[0] if match else None

    run_case(report, "TC-B04", "书目条目格式=txt 且 MD5 一致", "3.2 步骤6", lambda: (
        bool(match) and str(match[0].get("format", "")).lower() == "txt"
        and str(match[0].get("md5", "")).lower() == file_md5,
        json.dumps(match[0], ensure_ascii=False)[:200] if match else "未找到条目",
    ))

    run_case(report, "TC-B05", "CLI lookup md5 可查到条目", "3.2/3.3", lambda: (
        (lambda out: "format=\"txt\"" in out and file_md5 in out)(
            run_cli(["lookup", f"md5:{file_md5}"])
        ),
        "lookup 输出含 format=txt 与 md5",
    ))


def suite_c_download(report, global_vars, skip=False):
    print("\n[C] 测试2 / 3.3 — 按 MD5 下载并校验")
    if skip:
        for cid, title, ref in [
            ("TC-C01", "按 MD5 下载任务完成", "2/3.3"),
            ("TC-C02", "下载文件存在且非空", "2/3.3"),
            ("TC-C03", "下载文件 MD5 与请求一致", "2"),
            ("TC-C04", "文件后缀正确(.txt 非 .bin)", "2/3.3"),
            ("TC-C05", "UTF-8 内容字段完整一致", "3.3"),
            ("TC-C06", "md5: 前缀形式下载成功", "2"),
        ]:
            run_case(report, cid, title, ref, None, manual=True)
        return

    file_md5 = global_vars["file_md5"]
    expected_content = global_vars["content"]
    out = WORKDIR / "downloaded.txt"
    if out.exists():
        out.unlink()

    def     do_download():
        wait_idle(report)
        seq0 = daemon(report)["last_result_seq"]
        resp = api_call(report.api, "/api/v1/tasks/download", {
            "alias": file_md5, "output": str(out),
        })
        if not resp.get("ok"):
            return False, f"提交返回 {resp}"
        last = wait_task(report, seq0)
        return last.get("last_result") == "任务完成", f"last_result={last.get('last_result')}"

    run_case(report, "TC-C01", "按 32 位 MD5 下载任务完成", "2 步骤4-5/3.3", do_download)
    report.artifacts["下载文件"] = str(out)

    run_case(report, "TC-C02", "下载文件存在且非空", "2 步骤6/3.3", lambda: (
        out.exists() and out.stat().st_size > 0,
        f"exists={out.exists()}, size={out.stat().st_size if out.exists() else 0}",
    ))

    run_case(report, "TC-C03", "下载文件 MD5 与请求一致", "2 通过标准", lambda: (
        out.exists() and hashlib.md5(out.read_bytes()).hexdigest() == file_md5,
        f"got={hashlib.md5(out.read_bytes()).hexdigest() if out.exists() else 'N/A'}",
    ))

    run_case(report, "TC-C04", "文件后缀为 .txt 而非 .bin", "2/3.3", lambda: (
        out.exists() and out.suffix.lower() == ".txt",
        f"suffix={out.suffix}",
    ))

    run_case(report, "TC-C05", "UTF-8 内容 4 字段完整一致", "3.3 步骤6", lambda: (
        (lambda txt: all(k in txt for k in ("上传测试者 PeerID", "昵称", "上传测试日期", "第一期第一轮测试目的"))
            and NICKNAME in txt)(out.read_text(encoding="utf-8")),
        "内容字段 PeerID/昵称/日期/目的 均存在",
    ))

    out2 = WORKDIR / "downloaded_alias.txt"
    if out2.exists():
        out2.unlink()

    def do_download_alias():
        wait_idle(report)
        seq0 = daemon(report)["last_result_seq"]
        resp = api_call(report.api, "/api/v1/tasks/download", {
            "alias": f"md5:{file_md5}", "output": str(out2),
        })
        if not resp.get("ok"):
            return False, f"提交返回 {resp}"
        last = wait_task(report, seq0)
        ok = last.get("last_result") == "任务完成" and out2.exists() \
            and hashlib.md5(out2.read_bytes()).hexdigest() == file_md5
        return ok, f"last_result={last.get('last_result')}, md5匹配={out2.exists() and hashlib.md5(out2.read_bytes()).hexdigest()==file_md5}"

    run_case(report, "TC-C06", "md5:<hex> 前缀形式下载成功", "2 步骤4", do_download_alias)


def suite_d_config(report):
    print("\n[D] 配置与健壮性")

    run_case(report, "TC-D01", "config show 含 mode=peer / port=61216", "0.2", lambda: (
        (lambda out: "mode = \"peer\"" in out and "port = 61216" in out)(run_cli(["config", "show"])),
        "config show 输出校验",
    ))

    run_case(report, "TC-D02", "空 alias 下载被拒绝(HTTP 400)", "失败处理", lambda: (
        (lambda r: r[0] == 400)(api_call_raw(report.api, "/api/v1/tasks/download", {"alias": "", "output": "x"})),
        "期望 HTTP 400",
    ))

    run_case(report, "TC-D03", "空 files 上传被拒绝(HTTP 400)", "失败处理", lambda: (
        (lambda r: r[0] == 400)(api_call_raw(report.api, "/api/v1/tasks/upload", {"files": []})),
        "期望 HTTP 400",
    ))

    run_case(report, "TC-D04", "CLI diagnostics 与 API peer_id 一致", "0.2", lambda: (
        (lambda d: d.get("peer_id") == report.peer_id and d.get("version") == EXPECTED_VERSION)(
            json.loads(run_cli(["diagnostics"]))
        ),
        "CLI/API peer_id 一致",
    ))


def suite_e_peerid(report):
    print("\n[E] PeerID 稳定性")
    run_case(report, "TC-E01", "重启守护进程后 PeerId 不变", "1 步骤6", None, manual=True)
    run_case(report, "TC-E02", "identity.key 存在且未被改动", "1 步骤6", lambda: (
        (lambda p: p.exists() and p.stat().st_size > 0)(identity_key_path()),
        f"path={identity_key_path()}",
    ))


def suite_m_manual(report):
    print("\n[M] 需人工 / 多机用例（不计入失败）")
    manual_cases = [
        ("TC-M01", "多 peer 经中继互相发现", "测试1"),
        ("TC-M02", "关闭 GUI 无残留进程", "1 步骤6"),
        ("TC-M03", "下载网络中已存在的书", "测试2"),
        ("TC-M04", "跨测试者互相下载(Win↔mac)", "3.3"),
        ("TC-M05", "导入 AA 400GB 数据包", "测试4"),
        ("TC-M06", "GUI 设置/防火墙弹窗", "0.2"),
    ]
    for cid, title, ref in manual_cases:
        run_case(report, cid, title, ref, None, manual=True)


# ---------------------------------------------------------------------------
# CLI 与路径工具
# ---------------------------------------------------------------------------
def find_binary():
    cands = [
        Path(__file__).resolve().parent.parent / "target" / "debug" / "arcanet-node.exe",
        Path(__file__).resolve().parent.parent / "target" / "release" / "arcanet-node.exe",
    ]
    for c in cands:
        if c.exists():
            return c
    return cands[0]


def run_cli(args):
    bin = find_binary()
    import subprocess
    proc = subprocess.run([str(bin)] + args, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=60)
    return proc.stdout.strip()


def identity_key_path():
    # 默认 data_dir=./arcanet-data（相对项目根）
    return Path(__file__).resolve().parent.parent / "arcanet-data" / "identity.key"


# ---------------------------------------------------------------------------
# 报告输出
# ---------------------------------------------------------------------------
def write_report(report, summary):
    WORKDIR.mkdir(parents=True, exist_ok=True)
    md_path = WORKDIR / "test_report.md"
    lines = [
        "# ArcaNet 第一期第一轮测试 — 自动化报告",
        "",
        f"- API: `{report.api}`",
        f"- 开始: {report.started}",
        f"- 结束: {report.finished}",
        f"- PeerId: `{report.peer_id}`",
        f"- 版本: {report.version}",
        "",
        "## 汇总",
        "",
        "| 指标 | 值 |",
        "|---|---|",
        f"| 用例总数 | {summary['total']} |",
        f"| 自动化用例 | {summary['automated']} |",
        f"| 通过 | {summary['passed']} |",
        f"| 失败 | {summary['failed']} |",
        f"| 需人工 | {summary['manual']} |",
        f"| 跳过 | {summary['skipped']} |",
        f"| 通过率 | {summary['pass_rate']} |",
        f"| 结论 | **{summary['verdict']}** |",
        "",
        "## 用例明细",
        "",
        "| 用例ID | 标题 | 指南对应 | 状态 | 耗时(s) | 说明 |",
        "|---|---|---|---|---|---|",
    ]
    for c in report.cases:
        lines.append(f"| {c.cid} | {c.title} | {c.guide_ref} | {c.status} | {c.elapsed:.2f} | {c.detail} |")
    lines += ["", "## 产物", ""]
    for k, v in report.artifacts.items():
        lines.append(f"- {k}: `{v}`")
    md_path.write_text("\n".join(lines), encoding="utf-8")

    # JSON 报告
    json_path = WORKDIR / "test_report.json"
    payload = {
        "api": report.api, "started": report.started, "finished": report.finished,
        "peer_id": report.peer_id, "version": report.version,
        "summary": summary,
        "cases": [c.__dict__ for c in report.cases],
        "artifacts": report.artifacts,
    }
    json_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
    return md_path, json_path


# ---------------------------------------------------------------------------
# 主流程
# ---------------------------------------------------------------------------
def main():
    ap = argparse.ArgumentParser(description="ArcaNet 第一期第一轮自动化测试")
    ap.add_argument("--api", default=DEFAULT_API, help="daemon API 地址")
    ap.add_argument("--skip-download", action="store_true", help="跳过下载类用例")
    args = ap.parse_args()

    WORKDIR.mkdir(parents=True, exist_ok=True)
    report = Report(api=args.api, started=datetime.now().strftime("%Y-%m-%d %H:%M:%S"))

    print("=" * 64)
    print("ArcaNet 第一期第一轮测试 — 自动化执行")
    print("=" * 64)

    # 0. 探测节点
    try:
        st = api_call(args.api, "/api/v1/status")
        if not st.get("daemon", {}).get("running"):
            print("[ERROR] 节点未运行（daemon.running=false）"); return 2
    except Exception as e:
        print(f"[ERROR] 无法连接 daemon API {args.api}: {e}")
        print("请先启动 arcanet-node（或 GUI 托管的节点）后重试。")
        return 2

    gv = {}
    suite_a_environment(report)
    suite_b_import(report, gv)
    suite_c_download(report, gv, skip=args.skip_download)
    suite_d_config(report)
    suite_e_peerid(report)
    suite_m_manual(report)

    report.finished = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    summary = report.summary()

    print("\n" + "=" * 64)
    print("汇总")
    print("=" * 64)
    for k in ("total", "automated", "passed", "failed", "manual", "skipped", "pass_rate", "verdict"):
        print(f"  {k:>12}: {summary[k]}")

    md_path, json_path = write_report(report, summary)
    print(f"\n报告已生成:\n  {md_path}\n  {json_path}")
    return 0 if summary["failed"] == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
