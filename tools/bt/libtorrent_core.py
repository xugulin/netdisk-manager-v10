#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""网盘管理 V10 - 无界面 libtorrent BT sidecar（qBittorrent 同内核的薄封装）。

stdout 只输出 JSON Lines（每行一个 JSON 对象，立即 flush）；
诊断日志只写 stderr。由 Rust BtManager 以子进程方式启动并逐行解析 stdout。

用法与输出协议见同目录 README.md。
依赖：Python 3.9+ 与 libtorrent 2.x（``pip install libtorrent``）。
"""

from __future__ import annotations

import argparse
import json
import math
import os
import signal
import sys
import time
import warnings

# libtorrent 2.x 的 Python 绑定仍把部分方法标记为 deprecated（例如 ti.trackers()），
# 这些警告写 stderr 无害，但会让宿主日志变吵；这里只屏蔽 DeprecationWarning。
warnings.filterwarnings("ignore", category=DeprecationWarning)

try:
    import libtorrent as lt
except Exception as _import_exc:  # ImportError / DLL load failed 等
    _IMPORT_MSG = (
        "无法加载 libtorrent 模块，请先执行 pip install libtorrent（需要 2.x）："
        + str(_import_exc)
    )
    sys.stdout.write(
        json.dumps({"type": "error", "message": _IMPORT_MSG}, ensure_ascii=True) + "\n"
    )
    sys.stdout.flush()
    try:
        sys.stderr.write("[bt-sidecar] " + _IMPORT_MSG + "\n")
        sys.stderr.flush()
    except Exception:
        pass
    raise SystemExit(1)


# ---------------------------------------------------------------------------
# 常量
# ---------------------------------------------------------------------------

TRACKER_PREFIXES = ("http://", "https://", "udp://")
WEB_SEED_PREFIXES = ("http://", "https://")
MIN_INTERVAL_MS = 10
POLL_INTERVAL_S = 0.1

# SIGTERM / SIGINT / SIGBREAK 只置位，由主循环在安全点退出（不删除已下载数据）。
_STOP = {"requested": False, "signal": None}


class SidecarError(Exception):
    """可预期错误：输出 {"type":"error"} 并以退出码 1 结束。"""


class _OutputClosed(Exception):
    """stdout 的消费端已关闭（父进程杀掉/退出）。"""


# ---------------------------------------------------------------------------
# stdout / stderr
# ---------------------------------------------------------------------------


def _setup_streams() -> None:
    """管道场景下统一用 UTF-8；stdout 的 JSON 仍用 ensure_ascii=True（纯 ASCII）。"""
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")
        except Exception:
            pass


def emit(obj) -> None:
    """写一行 JSON 到 stdout 并立即 flush。"""
    try:
        sys.stdout.write(
            json.dumps(obj, ensure_ascii=True, separators=(",", ":")) + "\n"
        )
        sys.stdout.flush()
    except (BrokenPipeError, OSError) as exc:
        raise _OutputClosed() from exc


def log(message: str) -> None:
    """少量诊断日志只写 stderr，绝不污染 stdout。"""
    try:
        sys.stderr.write("[bt-sidecar] " + str(message) + "\n")
        sys.stderr.flush()
    except Exception:
        pass


def emit_error(message: str) -> None:
    try:
        emit({"type": "error", "message": str(message)})
    except _OutputClosed:
        pass


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


class _JsonArgumentParser(argparse.ArgumentParser):
    """argparse 的参数错误也按协议输出 JSON error 并 exit 1（--help 不受影响）。"""

    def error(self, message):  # type: ignore[override]
        emit_error("参数错误: " + str(message))
        raise SystemExit(1)


def build_parser() -> argparse.ArgumentParser:
    p = _JsonArgumentParser(
        prog="libtorrent_core.py",
        description=(
            "无界面 libtorrent BT sidecar（qBittorrent 同内核的薄封装）。\n"
            "stdout 逐行输出 JSON（meta / status / done / error），日志走 stderr。"
        ),
        epilog=(
            "示例:\n"
            "  python libtorrent_core.py --source a.torrent --save-dir D:\\Downloads\\bt \\\n"
            "      --trackers-file trackers.txt --listen-port 39800\n"
            "  python libtorrent_core.py --source \"magnet:?xt=urn:btih:...\" --save-dir D:\\dl \\\n"
            "      --metadata-timeout 120 --seed-time-min 0\n"
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
        add_help=True,
    )
    p.add_argument(
        "--source",
        required=True,
        metavar="MAGNET_OR_TORRENT",
        help="magnet: 链接，或本地 .torrent 文件路径",
    )
    p.add_argument(
        "--save-dir",
        required=True,
        metavar="DIR",
        help="保存根目录（不存在时自动递归创建）",
    )
    p.add_argument(
        "--trackers-file",
        default=None,
        metavar="TXT",
        help="tracker 列表文件：逐行读取，忽略空行与 # 开头行，支持 http/https/udp（ws 跳过）",
    )
    p.add_argument(
        "--listen-port",
        type=int,
        default=39800,
        metavar="PORT",
        help="监听端口，绑定 0.0.0.0:<PORT>（默认 39800）",
    )
    p.add_argument(
        "--max-peers",
        type=int,
        default=200,
        metavar="N",
        help="该 torrent 最大 peer 连接数（默认 200）",
    )
    p.add_argument(
        "--download-limit-bps",
        type=int,
        default=0,
        metavar="BPS",
        help="下载限速，字节/秒；0 表示不限（默认 0）",
    )
    p.add_argument(
        "--upload-limit-bps",
        type=int,
        default=0,
        metavar="BPS",
        help="上传限速，字节/秒；0 表示不限（默认 0）",
    )
    p.add_argument(
        "--seed-time-min",
        type=float,
        default=0.0,
        metavar="MIN",
        help="完成后继续做种的分钟数；0=完成即输出 done 并退出（默认 0）",
    )
    p.add_argument(
        "--metadata-timeout",
        type=float,
        default=120.0,
        metavar="SEC",
        help="magnet 等待元数据的超时秒数（默认 120）",
    )
    p.add_argument(
        "--interval-ms",
        type=int,
        default=500,
        metavar="MS",
        help="status JSON 的输出间隔，毫秒（默认 500）",
    )
    p.add_argument(
        "--web-seed",
        action="append",
        default=[],
        metavar="URL",
        help="web seed（HTTP/HTTPS）URL，可重复指定多次",
    )
    p.add_argument(
        "--disable-dht",
        action="store_true",
        help="禁用 DHT（默认启用）",
    )
    p.add_argument(
        "--disable-lsd",
        action="store_true",
        help="禁用 LSD 本地服务发现（默认启用）",
    )
    p.add_argument(
        "--disable-pex",
        action="store_true",
        help="禁用 PEX peer 交换（默认启用）",
    )
    return p


def validate_args(parser: argparse.ArgumentParser, args: argparse.Namespace) -> None:
    if not str(args.source or "").strip():
        parser.error("--source 不能为空")
    if not str(args.save_dir or "").strip():
        parser.error("--save-dir 不能为空")
    if not (1 <= int(args.listen_port) <= 65535):
        parser.error("--listen-port 必须在 1..65535 之间")
    if int(args.max_peers) < 1:
        parser.error("--max-peers 必须 >= 1")
    if int(args.download_limit_bps) < 0:
        parser.error("--download-limit-bps 不能为负数")
    if int(args.upload_limit_bps) < 0:
        parser.error("--upload-limit-bps 不能为负数")
    if not math.isfinite(args.seed_time_min) or args.seed_time_min < 0:
        parser.error("--seed-time-min 必须 >= 0")
    if not math.isfinite(args.metadata_timeout) or args.metadata_timeout <= 0:
        parser.error("--metadata-timeout 必须 > 0")
    if int(args.interval_ms) < MIN_INTERVAL_MS:
        parser.error("--interval-ms 必须 >= %d" % MIN_INTERVAL_MS)
    for url in args.web_seed or []:
        if not str(url).strip().lower().startswith(WEB_SEED_PREFIXES):
            parser.error("--web-seed 仅支持 http:// 或 https:// URL: %r" % (url,))


# ---------------------------------------------------------------------------
# tracker / web seed / 源处理
# ---------------------------------------------------------------------------


def _is_supported_tracker(url: str) -> bool:
    return str(url).strip().lower().startswith(TRACKER_PREFIXES)


def read_trackers_file(path: str):
    """读取 tracker 文件，返回去重后的受支持 URL 列表；保留文件顺序。"""
    try:
        with open(path, "r", encoding="utf-8-sig", errors="replace") as fh:
            raw_lines = fh.readlines()
    except OSError as exc:
        raise SidecarError("无法读取 trackers 文件 %r: %s" % (path, exc))

    urls = []
    seen = set()
    skipped = 0
    for raw in raw_lines:
        line = raw.strip().lstrip("\ufeff")
        if not line or line.startswith("#"):
            continue
        # tracker URL 不含空白；顺带容忍行尾注释。
        line = line.split()[0]
        if not _is_supported_tracker(line):
            skipped += 1
            continue
        if line in seen:
            continue
        seen.add(line)
        urls.append(line)
    if skipped:
        log(
            "trackers 文件中有 %d 行不受支持（仅支持 http/https/udp，ws/wss 等已跳过）"
            % skipped
        )
    return urls


def prepare_source(source: str):
    """返回 (kind, magnet_params, torrent_info)；kind 为 "magnet" 或 "torrent"。"""
    raw = str(source).strip()
    if raw.lower().startswith("magnet:"):
        try:
            params = lt.parse_magnet_uri(raw)
        except Exception as exc:
            raise SidecarError("无法解析 magnet 链接: %s" % exc)
        return "magnet", params, None
    if raw.lower().startswith(("http://", "https://")):
        raise SidecarError(
            "--source 仅支持 magnet: 链接或本地 .torrent 文件路径，不支持直接下载 .torrent URL"
        )
    path = os.path.abspath(os.path.expanduser(raw))
    if not os.path.exists(path):
        raise SidecarError("torrent 文件不存在: %s" % path)
    if not os.path.isfile(path):
        raise SidecarError("--source 不是文件: %s" % path)
    try:
        ti = lt.torrent_info(path)
    except Exception as exc:
        raise SidecarError("无法解析 .torrent 文件 %r: %s" % (raw, exc))
    return "torrent", None, ti


def _clear_pause_flags(params, args: argparse.Namespace) -> None:
    """add_torrent_params 默认带 paused/auto_managed：必须清掉才会真正开始传输。"""
    flags = int(params.flags)
    flags &= ~int(lt.torrent_flags.paused)
    flags &= ~int(lt.torrent_flags.auto_managed)
    if args.disable_dht:
        flags |= int(lt.torrent_flags.disable_dht)
    if args.disable_lsd:
        flags |= int(lt.torrent_flags.disable_lsd)
    if args.disable_pex:
        flags |= int(lt.torrent_flags.disable_pex)
    params.flags = flags


def _existing_torrent_trackers(ti):
    """(url, tier) 列表；ti.trackers() 在 2.1 绑定中带 deprecated 标记，已屏蔽警告。"""
    found = []
    try:
        for entry in ti.trackers():
            if isinstance(entry, dict):
                url, tier = entry.get("url"), entry.get("tier", 0)
            else:
                url, tier = getattr(entry, "url", None), getattr(entry, "tier", 0)
            if url:
                found.append((str(url), int(tier or 0)))
    except Exception:
        pass
    return found


def _tracker_entry_url(entry):
    """libtorrent 2.1.3.0 的 handle.trackers() 返回 list[dict]；ti.trackers() 返回对象。

    两种形态都兼容（实测：handle.trackers() 的元素是 dict，不是 announce_entry）。
    """
    if isinstance(entry, dict):
        url = entry.get("url")
    else:
        url = getattr(entry, "url", None)
    return str(url) if url else None


def _existing_torrent_seeds(ti):
    urls = []
    try:
        for seed in ti.web_seeds():
            if isinstance(seed, dict):
                url = seed.get("url")
            else:
                url = getattr(seed, "url", None)
            if url:
                urls.append(str(url))
    except Exception:
        pass
    return urls


def ensure_handle_sources(handle, planned_trackers, planned_seeds) -> None:
    """元数据就绪后核对 tracker / web seed 是否真的挂到了 handle 上，缺的补加。

    - .torrent：ti.add_tracker(...) 已在 add 之前完成，这里通常无需再做什么；
    - magnet：params.trackers / params.url_seeds 已随 add 提交，这里兜底确认；
      libtorrent 2.1 的 handle.add_tracker 接收 dict（AnnounceEntrydict）。
    """
    current = set()
    try:
        current = {
            url for url in (_tracker_entry_url(e) for e in handle.trackers()) if url
        }
    except Exception as exc:
        log("读取 handle.trackers() 失败（忽略）: %s" % exc)
    for url, tier in planned_trackers:
        if url in current:
            continue
        try:
            handle.add_tracker({"url": url, "tier": int(tier)})
            current.add(url)
            log("通过 handle.add_tracker 补加 tracker（tier=%d）: %s" % (int(tier), url))
        except Exception as exc:
            log("handle.add_tracker 失败 %s: %s" % (url, exc))

    current_seeds = set()
    try:
        current_seeds = {str(u) for u in handle.url_seeds()}
    except Exception as exc:
        log("读取 handle.url_seeds() 失败（忽略）: %s" % exc)
    for url in planned_seeds:
        if url in current_seeds:
            continue
        try:
            handle.add_url_seed(url)
            current_seeds.add(url)
            log("通过 handle.add_url_seed 补加 web seed: %s" % url)
        except Exception as exc:
            log("handle.add_url_seed 失败 %s: %s" % (url, exc))

    # 仅用于诊断的摘要：tracker 数量 / web seed 数量。
    try:
        log(
            "handle 就绪: trackers=%d, url_seeds=%d"
            % (len(handle.trackers()), len(handle.url_seeds()))
        )
    except Exception:
        pass


def create_session(args: argparse.Namespace):
    """创建 libtorrent 会话并应用全部 settings。"""
    settings = {
        # 仅 IPv4 监听；如需 IPv6 可改成 "0.0.0.0:<port>,[::]:<port>"。
        "listen_interfaces": "0.0.0.0:%d" % int(args.listen_port),
        # 默认 DHT / LSD / PEX 开；--disable-* 关闭。PEX 另有 torrent flag（见 _clear_pause_flags）。
        "enable_dht": not bool(args.disable_dht),
        "enable_lsd": not bool(args.disable_lsd),
        # 不自动改路由：禁用 UPnP / NAT-PMP 端口映射。
        "enable_upnp": False,
        "enable_natpmp": False,
        "allow_multiple_connections_per_ip": True,
        "alert_mask": 0,  # 不需要 alert 队列；状态全部由 handle.status() 轮询。
        # 退出/移除 torrent 时不再向 140+ 个 tracker 逐个发送 stopped 并等待超时：
        # 父进程收到 done 后会终止子进程，优雅退出/SIGTERM 也应快速返回。
        "stop_tracker_timeout": 0,
        "download_rate_limit": int(args.download_limit_bps),
        "upload_rate_limit": int(args.upload_limit_bps),
        # libtorrent 默认不限制局域网/回环 peer（ignore_limits_on_local_network=True）；
        # 这里让 --download-limit-bps / --upload-limit-bps 对本机 seeder/测试也一致生效。
        "ignore_limits_on_local_network": False,
        "connections_limit": int(args.max_peers),
        # tracker 文件里的每个 tracker 各占一个 tier；开启后所有 tier 都会并行 announce，
        # 避免只使用 tier 0 的第一个可用 tracker，让 xiu2 这类列表真正生效。
        "announce_to_all_tiers": True,
    }
    try:
        sp = lt.session_params()
        sp.settings = settings
        session = lt.session(sp)
    except Exception as exc:
        raise SidecarError("创建 libtorrent 会话失败: %s" % exc)
    return session


# ---------------------------------------------------------------------------
# torrent_info -> 文件列表 / 状态 -> JSON
# ---------------------------------------------------------------------------


def list_torrent_files(ti):
    """返回相对 save-dir 的文件列表 [{"path", "size"}]。

    实测 libtorrent 2.1.3.0：fs.file_path(i) 已经是相对 save_path 的路径——
    单文件为文件名（如 payload.bin），多文件为 <torrent 根目录名>/<文件相对路径>
    （如 mytorrent/sub/b.bin）；不能再手工加一次根目录名。已用本地 web seed
    下载两文件 torrent 并逐字节比对落盘文件验证。
    - 跳过 v2 对齐用的 pad 文件（flag_pad_file），它们不是用户文件。
    """
    fs = ti.layout()
    entries = []
    for i in range(fs.num_files()):
        try:
            flags = int(fs.file_flags(i))
            if flags & int(lt.file_storage.flag_pad_file):
                continue
        except Exception:
            pass
        rel = str(fs.file_path(i)).replace("\\", "/")
        entries.append((rel, int(fs.file_size(i))))

    if not entries:
        # 理论上不会发生；若全被当成 pad，至少不要把文件列表变成空。
        entries = [
            (
                str(fs.file_path(i)).replace("\\", "/"),
                int(fs.file_size(i)),
            )
            for i in range(fs.num_files())
        ]

    files = []
    for rel, size in entries:
        files.append({"path": rel, "size": size})
    return files


_STATE_NAMES = {}
try:
    _STATE_NAMES = {
        int(v): str(k) for k, v in lt.torrent_status.states.names.items()
    }
except Exception:
    _STATE_NAMES = {}


def _state_name(state) -> str:
    try:
        return _STATE_NAMES.get(int(state), str(state))
    except Exception:
        return str(state)


def build_meta(ti, save_path: str):
    files = list_torrent_files(ti)
    total = sum(int(f["size"]) for f in files)
    return {
        "type": "meta",
        "name": str(ti.name()),
        "total": total,
        "save_path": save_path,
        "files": files,
    }


def build_status(st, meta_total=None):
    """status JSON：字节/每秒；progress 归一化到 0..1。"""
    total = int(getattr(st, "total", 0) or 0)
    if meta_total is not None:
        total = int(meta_total)
    done = int(getattr(st, "total_done", 0) or 0)
    if total > 0:
        done = max(0, min(done, total))
    else:
        done = max(0, done)
    progress = float(getattr(st, "progress", 0.0) or 0.0)
    if not math.isfinite(progress):
        progress = 0.0
    progress = max(0.0, min(1.0, progress))
    return {
        "type": "status",
        "progress": round(progress, 6),
        "total": total,
        "done": done,
        "rate": int(getattr(st, "download_payload_rate", 0) or 0),
        "peers": int(getattr(st, "num_peers", 0) or 0),
        "seeds": int(getattr(st, "num_seeds", 0) or 0),
        "state": _state_name(getattr(st, "state", "")),
    }


def _torrent_error(st):
    """返回致命 torrent 错误文本；没有则 None。

    只看 errc（error_code），不把 st.error 当作致命错误——某些瞬时错误字符串
    不应让进程提前失败；magnet 拿不到元数据由 metadata-timeout 兜底。
    """
    try:
        ec = st.errc
    except Exception:
        return None
    if ec is None:
        return None
    try:
        code = int(ec.value()) if hasattr(ec, "value") else int(ec)
    except Exception:
        code = 0
    if code == 0:
        return None
    try:
        msg = str(ec.message())
    except Exception:
        msg = str(ec)
    return "%s (code=%d)" % (msg, code)


def _is_complete(st) -> bool:
    try:
        if bool(st.is_seeding):
            return True
    except Exception:
        pass
    try:
        wanted = int(st.total_wanted)
        done = int(st.total_wanted_done)
        if float(st.progress) >= 1.0 - 1e-9 and wanted > 0 and done >= wanted:
            return True
    except Exception:
        pass
    return False


def _sleep_interruptible(seconds: float) -> None:
    """分段 sleep，SIGTERM/SIGINT 置位后最多 ~0.1s 内退出。"""
    end = time.monotonic() + max(0.0, float(seconds))
    while not _STOP["requested"]:
        remaining = end - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(POLL_INTERVAL_S, remaining))


# ---------------------------------------------------------------------------
# 主流程
# ---------------------------------------------------------------------------


def run(args: argparse.Namespace) -> int:
    start = time.monotonic()
    poll_s = min(POLL_INTERVAL_S, max(0.01, args.interval_ms / 1000.0))
    interval_s = args.interval_ms / 1000.0
    seed_seconds = float(args.seed_time_min) * 60.0

    # --- 保存目录 ---
    save_path = os.path.abspath(os.path.expanduser(str(args.save_dir)))
    try:
        os.makedirs(save_path, exist_ok=True)
    except OSError as exc:
        raise SidecarError("无法创建保存目录 %r: %s" % (save_path, exc))
    if not os.path.isdir(save_path):
        raise SidecarError("--save-dir 不是目录: %s" % save_path)

    # --- tracker 文件 / web seed ---
    tracker_urls = (
        read_trackers_file(os.path.abspath(os.path.expanduser(args.trackers_file)))
        if args.trackers_file
        else []
    )
    requested_seeds = []
    for url in args.web_seed or []:
        url = str(url).strip()
        if url and url not in requested_seeds:
            requested_seeds.append(url)

    # --- 解析源 ---
    kind, magnet_params, source_ti = prepare_source(args.source)

    planned_external = []  # 从文件追加的 (url, tier)，用于 meta 就绪后核对 handle
    new_seed_urls = []
    if kind == "torrent":
        ti = source_ti
        params = lt.add_torrent_params()
        params.ti = ti

        existing = _existing_torrent_trackers(ti)
        existing_urls = {u for u, _ in existing}
        next_tier = max([t for _, t in existing], default=-1) + 1
        added = 0
        for url in tracker_urls:
            if url in existing_urls:
                continue
            try:
                ti.add_tracker(url, next_tier)
            except Exception as exc:
                log("ti.add_tracker 失败 %s: %s" % (url, exc))
                continue
            existing_urls.add(url)
            planned_external.append((url, next_tier))
            next_tier += 1
            added += 1
        log(
            ".torrent 内已有 %d 个 tracker，从文件追加 %d 个（tier 各自递增）"
            % (len(existing), added)
        )

        existing_seeds = _existing_torrent_seeds(ti)
        new_seed_urls = [u for u in requested_seeds if u not in existing_seeds]
        if new_seed_urls:
            # 2.1.3.0 绑定：url_seeds 是 list[str]（不接受 (url, tier) tuple）；tier 恒为 0。
            params.url_seeds = list(params.url_seeds or []) + new_seed_urls
        log(
            ".torrent 内已有 %d 个 web seed，新增 %d 个"
            % (len(existing_seeds), len(new_seed_urls))
        )
    else:
        params = magnet_params

        raw_trackers = list(params.trackers or [])
        raw_tiers = list(params.tracker_tiers or [])
        if len(raw_tiers) < len(raw_trackers):
            raw_tiers += [0] * (len(raw_trackers) - len(raw_tiers))
        embedded = []
        skipped = 0
        for i, url in enumerate(raw_trackers):
            if _is_supported_tracker(url):
                embedded.append((str(url), int(raw_tiers[i])))
            else:
                skipped += 1
        if skipped:
            log("magnet 内嵌 tracker 中有 %d 个不受支持（ws/wss 等），已跳过" % skipped)

        existing_urls = {u for u, _ in embedded}
        next_tier = max([t for _, t in embedded], default=-1) + 1
        added = 0
        for url in tracker_urls:
            if url in existing_urls:
                continue
            embedded.append((url, next_tier))
            existing_urls.add(url)
            planned_external.append((url, next_tier))
            next_tier += 1
            added += 1
        params.trackers = [u for u, _ in embedded]
        params.tracker_tiers = [t for _, t in embedded]
        log(
            "magnet 内嵌受支持 tracker %d 个，从文件追加 %d 个（共 %d 个，tier 各自递增）"
            % (len(embedded) - added, added, len(embedded))
        )

        existing_seeds = [str(u) for u in (params.url_seeds or [])]
        new_seed_urls = [u for u in requested_seeds if u not in existing_seeds]
        if new_seed_urls:
            # 同上：url_seeds 只接受 list[str]。
            params.url_seeds = list(params.url_seeds or []) + new_seed_urls
        log(
            "magnet 内嵌 web seed %d 个，新增 %d 个"
            % (len(existing_seeds), len(new_seed_urls))
        )

    # --- 通用参数 ---
    params.save_path = save_path
    params.max_connections = int(args.max_peers)
    _clear_pause_flags(params, args)

    # --- 会话与添加 ---
    session = create_session(args)
    try:
        handle = session.add_torrent(params)
    except Exception as exc:
        raise SidecarError("添加 torrent 失败: %s" % exc)

    try:
        log(
            "会话已启动: listen=0.0.0.0:%d (实际端口 %s), max_peers=%d, "
            "dht=%s, lsd=%s, pex=%s, upnp=off, natpmp=off, limits(rx/tx)=%d/%d B/s"
            % (
                int(args.listen_port),
                session.listen_port(),
                int(args.max_peers),
                "off" if args.disable_dht else "on",
                "off" if args.disable_lsd else "on",
                "off" if args.disable_pex else "on",
                int(args.download_limit_bps),
                int(args.upload_limit_bps),
            )
        )
    except Exception:
        pass

    ti = source_ti  # .torrent 立即有；magnet 需等 has_metadata
    meta_emitted = False
    meta_total = None
    files_cache = []
    done_emitted = False
    completed_at = None
    next_status = start

    try:
        while True:
            if _STOP["requested"]:
                log("收到退出信号，优雅停止（保留已下载文件）")
                return 0

            now = time.monotonic()
            try:
                st = handle.status()
            except Exception as exc:
                raise SidecarError("读取 torrent 状态失败: %s" % exc)

            # 1) 元数据就绪：输出 meta（只一次），并核对 tracker / web seed。
            if not meta_emitted:
                if ti is None and bool(getattr(st, "has_metadata", False)):
                    try:
                        ti = handle.torrent_file()
                    except Exception:
                        ti = None
                if ti is not None:
                    meta = build_meta(ti, save_path)
                    emit(meta)
                    meta_emitted = True
                    meta_total = int(meta["total"])
                    files_cache = meta["files"]
                    log(
                        "元数据就绪: name=%s, total=%d bytes, files=%d"
                        % (meta["name"], meta_total, len(files_cache))
                    )
                    ensure_handle_sources(handle, planned_external, new_seed_urls)
                    next_status = now  # 立即输出首条 status
                elif now - start >= args.metadata_timeout:
                    raise SidecarError(
                        "获取元数据超时: %.3g 秒内未收到 metadata（magnet）"
                        % args.metadata_timeout
                    )

            # 2) 致命 torrent 错误 / handle 失效。
            err_text = _torrent_error(st)
            if err_text:
                raise SidecarError("torrent 错误: %s" % err_text)
            if not handle.is_valid():
                raise SidecarError("torrent handle 已失效")

            # 3) 按 interval 输出 status。
            status_sent = False
            if now >= next_status:
                emit(build_status(st, meta_total))
                next_status = now + interval_s
                status_sent = True

            # 4) 完成：先给一条 progress=1 的 status，再输出 done（只一次）。
            if meta_emitted and not done_emitted and _is_complete(st):
                if not status_sent:
                    emit(build_status(st, meta_total))
                elapsed = round(time.monotonic() - start, 3)
                emit(
                    {
                        "type": "done",
                        "save_path": save_path,
                        "files": files_cache,
                        "elapsed_s": elapsed,
                    }
                )
                done_emitted = True
                completed_at = time.monotonic()
                if seed_seconds <= 0:
                    log(
                        "下载完成，耗时 %.3fs；seed-time-min=0，输出 done 后退出"
                        % elapsed
                    )
                    return 0
                log(
                    "下载完成，耗时 %.3fs；继续做种 %.6g 分钟（收到 done 后父进程可随时终止；"
                    "若不终止则到期自行退出）"
                    % (elapsed, args.seed_time_min)
                )

            # 5) seed-time-min > 0：done 之后继续做种 N 分钟，然后退出 0。
            if (
                done_emitted
                and seed_seconds > 0
                and completed_at is not None
                and (time.monotonic() - completed_at) >= seed_seconds
            ):
                log("做种 %.6g 分钟已满，退出" % args.seed_time_min)
                return 0

            _sleep_interruptible(poll_s)
    finally:
        # 只移除 torrent，绝不删除已下载文件。
        _cleanup_started = time.monotonic()
        try:
            session.remove_torrent(handle)
        except Exception:
            pass
        _cleanup_s = time.monotonic() - _cleanup_started
        if _cleanup_s >= 0.2:
            log("会话清理耗时 %.3fs（已保留下载文件）" % _cleanup_s)


def main(argv=None) -> int:
    _setup_streams()

    def _on_signal(signum, _frame):
        _STOP["requested"] = True
        _STOP["signal"] = signum

    for sig_name in ("SIGINT", "SIGTERM", "SIGBREAK"):
        sig = getattr(signal, sig_name, None)
        if sig is not None:
            try:
                signal.signal(sig, _on_signal)
            except (ValueError, OSError):
                pass

    parser = build_parser()
    args = parser.parse_args(argv)
    validate_args(parser, args)

    try:
        return run(args)
    except SidecarError as exc:
        log("错误: %s" % exc)
        emit_error(str(exc))
        return 1
    except _OutputClosed:
        return 0
    except KeyboardInterrupt:
        log("收到 KeyboardInterrupt，优雅停止（保留已下载文件）")
        return 0
    except Exception as exc:  # 兜底：仍按协议输出 error，避免父进程只看到裸 traceback
        msg = "%s: %s" % (type(exc).__name__, exc)
        log("未预期错误: " + msg)
        emit_error("未预期错误: " + msg)
        return 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except BrokenPipeError:
        try:
            sys.stdout.close()
        except Exception:
            pass
        raise SystemExit(0)
