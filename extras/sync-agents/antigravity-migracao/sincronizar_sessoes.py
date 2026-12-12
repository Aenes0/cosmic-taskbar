#!/usr/bin/env python3
"""Mantém as sessões sincronizadas entre agy CLI e Antigravity Desktop.

Espelha bidirecionalmente (nunca apaga sessões):
  - ~/.gemini/antigravity-cli/  <->  ~/.gemini/antigravity/
    - conversations/*.db (via sqlite3 backup, seguro com WAL)
    - conversations/*.pb
    - annotations/*.pbtxt
    - brain/<uuid>/
    - conversation_summaries.db (apenas sessões existentes em disco no destino,
      preservando app_data_dir/source locais e preenchendo títulos vazios)
    - ~/.gemini/config/projects/default-cli-project.json (mantém projetos do
      agy CLI vinculados ao CLI Project e restaura se resetado em troca de conta)

Uso:
  sincronizar_sessoes.py [--dry-run]
"""
from __future__ import annotations

import fcntl
import json
import os
import re
import shutil
import sqlite3
import stat
import sys
import tarfile
import tempfile
import time
import urllib.parse
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path

BACKUPS_KEPT = 20
BACKUP_MIN_INTERVAL_SECONDS = 3600
ACTIVE_GRACE_SECONDS = 5.0
FILE_ACTIVE_GRACE_SECONDS = 3.0
MTIME_TOLERANCE_SECONDS = 2.0
ANNOTATION_MTIME_TOLERANCE_SECONDS = 1.0

SUMMARY_COLUMNS = (
    "conversation_id",
    "title",
    "preview",
    "step_count",
    "last_modified_time",
    "workspace_uris",
    "status",
    "source",
    "project_id",
    "agent_name",
    "parent_conversation_id",
    "nesting_depth",
    "battle_id",
    "winning_conversation_id",
    "not_fully_idle",
    "killed",
    "last_user_input_time",
    "last_user_input_step_index",
    "app_data_dir",
    "raw_summary",
    "group_id",
)

ANNOTATION_TITLE_RE = re.compile(r'^title:\s*"((?:[^"\\]|\\.)*)"', re.MULTILINE)
CLI_SOURCE_NAME = "CORTEX_TRAJECTORY_SOURCE_CLI"
CLI_SOURCE_ENUM = 17
DESKTOP_SOURCE_ENUM = 1


def _encode_varint(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def _encode_field_bytes(fnum: int, payload: bytes) -> bytes:
    return _encode_varint((fnum << 3) | 2) + _encode_varint(len(payload)) + payload


def _decode_varint(buf: bytes, i: int) -> tuple[int, int]:
    shift = 0
    val = 0
    n = len(buf)
    while i < n:
        b = buf[i]
        i += 1
        val |= (b & 0x7F) << shift
        if not (b & 0x80):
            return val, i
        shift += 7
        if shift > 70:
            raise ValueError("varint overflow")
    raise ValueError("truncated varint")


def _iter_raw_fields(buf: bytes):
    """Itera campos protobuf preservando os bytes originais de cada campo."""
    i = 0
    n = len(buf)
    while i < n:
        start = i
        tag, i = _decode_varint(buf, i)
        fnum, wtype = tag >> 3, tag & 7
        if fnum == 0:
            raise ValueError("invalid field number 0")
        if wtype == 0:
            val, i = _decode_varint(buf, i)
            yield fnum, wtype, val, buf[start:i]
        elif wtype == 1:
            if i + 8 > n:
                raise ValueError("truncated fixed64")
            val = buf[i : i + 8]
            i += 8
            yield fnum, wtype, val, buf[start:i]
        elif wtype == 2:
            ln, i = _decode_varint(buf, i)
            if i + ln > n:
                raise ValueError("truncated length-delimited")
            val = buf[i : i + ln]
            i += ln
            yield fnum, wtype, val, buf[start:i]
        elif wtype == 5:
            if i + 4 > n:
                raise ValueError("truncated fixed32")
            val = buf[i : i + 4]
            i += 4
            yield fnum, wtype, val, buf[start:i]
        else:
            raise ValueError(f"unsupported wire type {wtype}")


def extract_f15(raw: bytes | None) -> bytes | None:
    """Extrai o submensagem field 15 (annotations) de um raw_summary protobuf."""
    if not raw:
        return None
    try:
        for fnum, wtype, val, _ in _iter_raw_fields(raw):
            if fnum == 15 and wtype == 2:
                return val
    except ValueError:
        return None
    return None


def sanitize_raw_summary(
    raw: bytes | None,
    fallback_title: str = "",
    fallback_f15: bytes | None = None,
) -> tuple[bytes | None, bool]:
    """Remove field 20 == 17 (CORTEX_TRAJECTORY_SOURCE_CLI) e restaura field 15 se ausente."""
    if not raw:
        return raw, False
    try:
        fields = list(_iter_raw_fields(raw))
    except ValueError:
        return raw, False

    out = bytearray()
    changed = False
    has_f15 = False
    for fnum, wtype, val, raw_slice in fields:
        if fnum == 20 and wtype == 0 and val == CLI_SOURCE_ENUM:
            changed = True
            continue
        if fnum == 15 and wtype == 2:
            has_f15 = True
        out.extend(raw_slice)

    if not has_f15:
        f15 = fallback_f15
        if not f15 and fallback_title:
            f15 = _encode_field_bytes(1, fallback_title.encode("utf-8"))
        if f15:
            out.extend(_encode_field_bytes(15, f15))
            changed = True

    return (bytes(out) if changed else raw), changed


def normalize_desktop_convo_source(db_path: Path) -> None:
    """Converte trajectory_meta.source=17 (CLI) para 1 (Desktop) no banco copiado para o Desktop."""
    try:
        with closing(sqlite3.connect(str(db_path), timeout=5.0)) as con:
            tbl = con.execute(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='trajectory_meta'"
            ).fetchone()
            if not tbl:
                return
            con.execute(
                "UPDATE trajectory_meta SET source = ? WHERE source = ?",
                (DESKTOP_SOURCE_ENUM, CLI_SOURCE_ENUM),
            )
            con.commit()
            try:
                con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            except sqlite3.Error:
                pass
    except sqlite3.Error:
        pass


def open_sqlite_readonly(db_path: Path, timeout: float = 5.0) -> sqlite3.Connection:
    """Abre banco SQLite em modo somente-leitura para não disparar checkpoint/fsnotify na origem."""
    try:
        return sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=timeout)
    except sqlite3.Error:
        return sqlite3.connect(str(db_path), timeout=timeout)


def sanitize_hub_summaries_proto(
    desktop_dir: Path,
    titles_by_id: dict[str, str],
    f15_by_id: dict[str, bytes],
    dry_run: bool = False,
) -> int:
    """Remove field 20 == 17 e restaura field 15 em agyhub_summaries_proto.pb."""
    proto_path = desktop_dir / "agyhub_summaries_proto.pb"
    if not proto_path.exists():
        return 0
    orig = proto_path.read_bytes()
    if not orig:
        return 0
    try:
        top_fields = list(_iter_raw_fields(orig))
    except ValueError:
        return 0

    new_proto = bytearray()
    changed_count = 0
    for fnum, wtype, val, raw_slice in top_fields:
        if fnum == 1 and wtype == 2:
            try:
                entry_fields = list(_iter_raw_fields(val))
            except ValueError:
                new_proto.extend(raw_slice)
                continue
            cid = ""
            for ef, ew, ev, _ in entry_fields:
                if ef == 1 and ew == 2:
                    cid = ev.decode("utf-8", "replace")
                    break
            new_entry = bytearray()
            entry_changed = False
            for ef, ew, ev, eslice in entry_fields:
                if ef == 2 and ew == 2:
                    san, ch = sanitize_raw_summary(
                        ev,
                        fallback_title=titles_by_id.get(cid, ""),
                        fallback_f15=f15_by_id.get(cid),
                    )
                    if ch and san is not None:
                        entry_changed = True
                        new_entry.extend(_encode_field_bytes(2, san))
                    else:
                        new_entry.extend(eslice)
                else:
                    new_entry.extend(eslice)
            if entry_changed:
                changed_count += 1
                new_proto.extend(_encode_field_bytes(1, bytes(new_entry)))
            else:
                new_proto.extend(raw_slice)
        else:
            new_proto.extend(raw_slice)

    if changed_count > 0 and not dry_run:
        payload = bytes(new_proto)
        # Valida round-trip antes de substituir atomicamente
        if len(list(_iter_raw_fields(payload))) != len(top_fields):
            raise RuntimeError("Falha na validação do agyhub_summaries_proto.pb")
        tmp = proto_path.with_name(f".{proto_path.name}.tmp")
        try:
            tmp.write_bytes(payload)
            os.chmod(tmp, 0o600)
            os.replace(tmp, proto_path)
        except BaseException:
            tmp.unlink(missing_ok=True)
            raise

    return changed_count


@dataclass(frozen=True)
class Paths:
    """Caminhos de origem/destino, backups, estado de projetos e lock para sincronização."""

    cli_dir: Path
    desktop_dir: Path
    backups_dir: Path
    lock_file: Path
    projects_dir: Path | None = None
    cli_project_state_file: Path | None = None


DEFAULT_PATHS = Paths(
    cli_dir=Path.home() / ".gemini/antigravity-cli",
    desktop_dir=Path.home() / ".gemini/antigravity",
    backups_dir=Path.home() / "antigravity-migracao/backup-sessoes",
    lock_file=Path.home() / "antigravity-migracao/.sincronizar_sessoes.lock",
    projects_dir=Path.home() / ".gemini/config/projects",
    cli_project_state_file=Path.home() / "antigravity-migracao/cli_project_resources.json",
)


def log(msg: str) -> None:
    """Imprime mensagem de log com flush imediato."""
    print(msg, flush=True)


def effective_mtime(db_path: Path) -> float:
    """Retorna o maior mtime entre o arquivo .db e seu eventual -wal não-vazio."""
    mtimes: list[float] = []
    try:
        mtimes.append(db_path.stat().st_mtime)
    except OSError:
        pass
    wal = db_path.with_name(db_path.name + "-wal")
    try:
        st = wal.stat()
        if st.st_size > 0:
            mtimes.append(st.st_mtime)
    except OSError:
        pass
    return max(mtimes) if mtimes else 0.0


def step_count(db_path: Path) -> int:
    """Retorna a quantidade de linhas em steps ou -1 se ilegível."""
    try:
        with closing(open_sqlite_readonly(db_path, timeout=5.0)) as con:
            row = con.execute("SELECT COUNT(*) FROM steps").fetchone()
            return int(row[0]) if row else 0
    except (sqlite3.Error, OSError):
        return -1


def parse_annotation_title(pbtxt_path: Path) -> str:
    """Extrai o campo title de um arquivo .pbtxt de anotação."""
    try:
        text = pbtxt_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    m = ANNOTATION_TITLE_RE.search(text)
    if not m:
        return ""
    raw = m.group(1)
    try:
        return bytes(raw, "utf-8").decode("unicode_escape")
    except UnicodeDecodeError:
        return raw.replace('\\"', '"').replace("\\\\", "\\")


def write_bytes_atomic(dst: Path, data: bytes, mtime: float) -> None:
    """Grava bytes atomicamente preservando mtime."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.with_name(f".{dst.name}.tmp")
    try:
        tmp.write_bytes(data)
        os.utime(tmp, (mtime, mtime))
        os.replace(tmp, dst)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def copy_sqlite_new(
    src: Path, dst: Path, mtime: float, normalize_desktop_source: bool = False
) -> None:
    """Copia um banco SQLite novo via sqlite3 backup para arquivo temporário e substitui."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.with_name(f".{dst.name}.tmp")
    tmp.unlink(missing_ok=True)
    try:
        with closing(open_sqlite_readonly(src, timeout=5.0)) as src_con:
            with closing(sqlite3.connect(str(tmp), timeout=10.0)) as tmp_con:
                src_con.backup(tmp_con)
        if normalize_desktop_source:
            normalize_desktop_convo_source(tmp)
        os.utime(tmp, (mtime, mtime))
        os.replace(tmp, dst)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def copy_sqlite_inplace(
    src: Path, dst: Path, mtime: float, normalize_desktop_source: bool = False
) -> None:
    """Atualiza um banco SQLite existente in-place via sqlite3 backup e checkpoint WAL."""
    with closing(open_sqlite_readonly(src, timeout=5.0)) as src_con:
        with closing(sqlite3.connect(str(dst), timeout=10.0)) as dst_con:
            src_con.backup(dst_con)
            try:
                dst_con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            except sqlite3.Error:
                pass
            dst_con.commit()
    if normalize_desktop_source:
        normalize_desktop_convo_source(dst)
    os.utime(dst, (mtime, mtime))
    wal = dst.with_name(dst.name + "-wal")
    if wal.exists():
        try:
            os.utime(wal, (mtime, mtime))
        except OSError:
            pass


def backup_metadata(paths: Paths) -> None:
    """Cria backup tar.gz leve de conversation_summaries.db e annotations (máx 1/hora)."""
    paths.backups_dir.mkdir(parents=True, exist_ok=True)
    existing = sorted(paths.backups_dir.glob("*.tar.gz"), key=lambda p: p.stat().st_mtime)
    if existing and time.time() - existing[-1].stat().st_mtime < BACKUP_MIN_INTERVAL_SECONDS:
        return

    target = paths.backups_dir / f"{time.strftime('%Y%m%d-%H%M%S')}.tar.gz"
    tmp_target = target.with_name(f".{target.name}.tmp")
    try:
        with tempfile.TemporaryDirectory() as tmpdir:
            stage = Path(tmpdir)
            for label, side_dir in (("antigravity-cli", paths.cli_dir), ("antigravity", paths.desktop_dir)):
                side_stage = stage / label
                side_stage.mkdir(parents=True, exist_ok=True)
                sum_db = side_dir / "conversation_summaries.db"
                if sum_db.exists():
                    snap = side_stage / "conversation_summaries.db"
                    with closing(open_sqlite_readonly(sum_db, timeout=5.0)) as src_con:
                        with closing(sqlite3.connect(str(snap), timeout=10.0)) as dst_con:
                            src_con.backup(dst_con)
                proto_pb = side_dir / "agyhub_summaries_proto.pb"
                if proto_pb.exists():
                    shutil.copy2(proto_pb, side_stage / proto_pb.name)
                ann_dir = side_dir / "annotations"
                if ann_dir.is_dir():
                    shutil.copytree(ann_dir, side_stage / "annotations", symlinks=False)

            if paths.projects_dir is not None:
                cli_proj = paths.projects_dir / "default-cli-project.json"
                if cli_proj.is_file():
                    proj_stage = stage / "projects"
                    proj_stage.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(cli_proj, proj_stage / cli_proj.name)

            with tarfile.open(tmp_target, "w:gz") as tar:
                for item in sorted(stage.iterdir()):
                    tar.add(item, arcname=item.name)
        os.replace(tmp_target, target)
    except BaseException:
        tmp_target.unlink(missing_ok=True)
        raise

    log(f"Backup: {target}")
    for old in (existing + [target])[:-BACKUPS_KEPT]:
        old.unlink(missing_ok=True)


@dataclass(frozen=True)
class DbAction:
    kind: str  # "nova" | "atualizada"
    direction: str
    src: Path
    dst: Path
    src_mtime: float


@dataclass(frozen=True)
class FileAction:
    kind: str
    category: str
    direction: str
    src: Path
    dst: Path
    src_mtime: float


@dataclass(frozen=True)
class SummaryChange:
    direction: str
    dst_db: Path
    op: str  # "insert" | "update" | "title"
    conversation_id: str
    values: tuple


def plan_db_actions(cli_dir: Path, desktop_dir: Path, now: float) -> tuple[list[DbAction], list[str]]:
    """Planeja cópias e atualizações de conversations/*.db entre CLI e Desktop."""
    actions: list[DbAction] = []
    skipped: list[str] = []

    cli_conv = cli_dir / "conversations"
    desk_conv = desktop_dir / "conversations"
    cli_map = {p.name: p for p in cli_conv.glob("*.db")} if cli_conv.is_dir() else {}
    desk_map = {p.name: p for p in desk_conv.glob("*.db")} if desk_conv.is_dir() else {}

    for name in sorted(set(cli_map) | set(desk_map)):
        c_path = cli_map.get(name)
        d_path = desk_map.get(name)

        if c_path and not d_path:
            c_mtime = effective_mtime(c_path)
            if now - c_mtime < ACTIVE_GRACE_SECONDS:
                skipped.append(f"[ativo/ignorado] cli->desktop conversations/{name}")
                continue
            if step_count(c_path) < 0:
                skipped.append(f"[ilegivel/ignorado] cli conversations/{name}")
                continue
            actions.append(DbAction("nova", "cli->desktop", c_path, desk_conv / name, c_mtime))
        elif d_path and not c_path:
            d_mtime = effective_mtime(d_path)
            if now - d_mtime < ACTIVE_GRACE_SECONDS:
                skipped.append(f"[ativo/ignorado] desktop->cli conversations/{name}")
                continue
            if step_count(d_path) < 0:
                skipped.append(f"[ilegivel/ignorado] desktop conversations/{name}")
                continue
            actions.append(DbAction("nova", "desktop->cli", d_path, cli_conv / name, d_mtime))
        elif c_path and d_path:
            c_mtime = effective_mtime(c_path)
            d_mtime = effective_mtime(d_path)
            if now - c_mtime < ACTIVE_GRACE_SECONDS or now - d_mtime < ACTIVE_GRACE_SECONDS:
                skipped.append(f"[ativo/ignorado] conversations/{name}")
                continue
            if c_mtime > d_mtime + MTIME_TOLERANCE_SECONDS:
                src, dst, src_mtime, direction = c_path, d_path, c_mtime, "cli->desktop"
            elif d_mtime > c_mtime + MTIME_TOLERANCE_SECONDS:
                src, dst, src_mtime, direction = d_path, c_path, d_mtime, "desktop->cli"
            else:
                continue
            src_steps = step_count(src)
            dst_steps = step_count(dst)
            if src_steps < 0 or dst_steps < 0:
                skipped.append(f"[ilegivel/ignorado] {direction} conversations/{name}")
                continue
            if src_steps >= dst_steps:
                actions.append(DbAction("atualizada", direction, src, dst, src_mtime))

    return actions, skipped


def plan_pb_actions(cli_dir: Path, desktop_dir: Path, now: float) -> list[FileAction]:
    """Planeja cópias de conversations/*.pb."""
    actions: list[FileAction] = []
    cli_conv = cli_dir / "conversations"
    desk_conv = desktop_dir / "conversations"
    cli_map = {p.name: p for p in cli_conv.glob("*.pb")} if cli_conv.is_dir() else {}
    desk_map = {p.name: p for p in desk_conv.glob("*.pb")} if desk_conv.is_dir() else {}

    for name in sorted(set(cli_map) | set(desk_map)):
        c_path = cli_map.get(name)
        d_path = desk_map.get(name)
        if c_path and not d_path:
            c_mtime = c_path.stat().st_mtime
            if now - c_mtime >= FILE_ACTIVE_GRACE_SECONDS:
                actions.append(FileAction("nova", "pb", "cli->desktop", c_path, desk_conv / name, c_mtime))
        elif d_path and not c_path:
            d_mtime = d_path.stat().st_mtime
            if now - d_mtime >= FILE_ACTIVE_GRACE_SECONDS:
                actions.append(FileAction("nova", "pb", "desktop->cli", d_path, cli_conv / name, d_mtime))
        elif c_path and d_path:
            c_mtime = c_path.stat().st_mtime
            d_mtime = d_path.stat().st_mtime
            if now - c_mtime < FILE_ACTIVE_GRACE_SECONDS or now - d_mtime < FILE_ACTIVE_GRACE_SECONDS:
                continue
            if c_mtime > d_mtime + MTIME_TOLERANCE_SECONDS:
                actions.append(FileAction("atualizada", "pb", "cli->desktop", c_path, d_path, c_mtime))
            elif d_mtime > c_mtime + MTIME_TOLERANCE_SECONDS:
                actions.append(FileAction("atualizada", "pb", "desktop->cli", d_path, c_path, d_mtime))
    return actions


def plan_annotation_actions(cli_dir: Path, desktop_dir: Path) -> list[FileAction]:
    """Planeja cópias/atualizações de annotations/*.pbtxt."""
    actions: list[FileAction] = []
    cli_ann = cli_dir / "annotations"
    desk_ann = desktop_dir / "annotations"
    cli_map = {p.name: p for p in cli_ann.glob("*.pbtxt")} if cli_ann.is_dir() else {}
    desk_map = {p.name: p for p in desk_ann.glob("*.pbtxt")} if desk_ann.is_dir() else {}

    for name in sorted(set(cli_map) | set(desk_map)):
        c_path = cli_map.get(name)
        d_path = desk_map.get(name)
        if c_path and not d_path:
            actions.append(FileAction("nova", "annotation", "cli->desktop", c_path, desk_ann / name, c_path.stat().st_mtime))
        elif d_path and not c_path:
            actions.append(FileAction("nova", "annotation", "desktop->cli", d_path, cli_ann / name, d_path.stat().st_mtime))
        elif c_path and d_path:
            c_mtime = c_path.stat().st_mtime
            d_mtime = d_path.stat().st_mtime
            if c_mtime > d_mtime + ANNOTATION_MTIME_TOLERANCE_SECONDS:
                if c_path.read_bytes() != d_path.read_bytes():
                    actions.append(FileAction("atualizada", "annotation", "cli->desktop", c_path, d_path, c_mtime))
            elif d_mtime > c_mtime + ANNOTATION_MTIME_TOLERANCE_SECONDS:
                if d_path.read_bytes() != c_path.read_bytes():
                    actions.append(FileAction("atualizada", "annotation", "desktop->cli", d_path, c_path, d_mtime))
    return actions


def iter_brain_files(brain_root: Path) -> dict[Path, os.stat_result]:
    """Lista arquivos regulares dentro de brain/<uuid>/ ignorando symlinks e temporários."""
    files: dict[Path, os.stat_result] = {}
    if not brain_root.is_dir():
        return files
    for entry in brain_root.iterdir():
        if not entry.is_dir() or entry.is_symlink():
            continue
        for dirpath, dirnames, filenames in os.walk(entry, followlinks=False):
            # Evita seguir subdiretórios que sejam symlinks
            dirnames[:] = [d for d in dirnames if not (Path(dirpath) / d).is_symlink()]
            for fname in filenames:
                if fname.endswith(".tmp") or (fname.startswith(".") and fname.endswith(".tmp")):
                    continue
                full = Path(dirpath) / fname
                try:
                    st = full.lstat()
                except OSError:
                    continue
                if not stat.S_ISREG(st.st_mode):
                    continue
                files[full.relative_to(brain_root)] = st
    return files


def plan_brain_actions(cli_dir: Path, desktop_dir: Path, now: float) -> list[FileAction]:
    """Planeja sincronização bidirecional de arquivos em brain/<uuid>/."""
    actions: list[FileAction] = []
    cli_brain = cli_dir / "brain"
    desk_brain = desktop_dir / "brain"
    cli_files = iter_brain_files(cli_brain)
    desk_files = iter_brain_files(desk_brain)

    for rel in sorted(set(cli_files) | set(desk_files)):
        c_st = cli_files.get(rel)
        d_st = desk_files.get(rel)
        if c_st and not d_st:
            actions.append(FileAction("nova", "brain", "cli->desktop", cli_brain / rel, desk_brain / rel, c_st.st_mtime))
        elif d_st and not c_st:
            actions.append(FileAction("nova", "brain", "desktop->cli", desk_brain / rel, cli_brain / rel, d_st.st_mtime))
        elif c_st and d_st:
            if c_st.st_mtime > d_st.st_mtime + MTIME_TOLERANCE_SECONDS and now - c_st.st_mtime >= FILE_ACTIVE_GRACE_SECONDS:
                actions.append(FileAction("atualizada", "brain", "cli->desktop", cli_brain / rel, desk_brain / rel, c_st.st_mtime))
            elif d_st.st_mtime > c_st.st_mtime + MTIME_TOLERANCE_SECONDS and now - d_st.st_mtime >= FILE_ACTIVE_GRACE_SECONDS:
                actions.append(FileAction("atualizada", "brain", "desktop->cli", desk_brain / rel, cli_brain / rel, d_st.st_mtime))
    return actions


def disk_conversation_ids(side_dir: Path) -> set[str]:
    """IDs de conversa com arquivo .db ou .pb presente no disco."""
    conv = side_dir / "conversations"
    if not conv.is_dir():
        return set()
    ids = {p.stem for p in conv.glob("*.db")}
    ids |= {p.stem for p in conv.glob("*.pb")}
    return ids


def load_summary_rows(db_path: Path) -> dict[str, tuple]:
    """Carrega todas as linhas de conversation_summaries indexadas por conversation_id."""
    if not db_path.exists():
        return {}
    cols = ", ".join(SUMMARY_COLUMNS)
    with closing(open_sqlite_readonly(db_path, timeout=5.0)) as con:
        rows = con.execute(f"SELECT {cols} FROM conversation_summaries").fetchall()
    return {row[0]: row for row in rows}


def plan_summary_changes(
    cli_dir: Path,
    desktop_dir: Path,
    cli_disk_ids: set[str],
    desk_disk_ids: set[str],
    projected_annotations: dict[Path, Path],
) -> tuple[list[SummaryChange], dict[str, str], dict[str, bytes]]:
    """Planeja inserções, atualizações, títulos e higienização de source em conversation_summaries.db."""
    idx = {col: i for i, col in enumerate(SUMMARY_COLUMNS)}
    changes: list[SummaryChange] = []

    sides = (
        ("cli->desktop", cli_dir, desktop_dir, "antigravity", desk_disk_ids),
        ("desktop->cli", desktop_dir, cli_dir, "antigravity-cli", cli_disk_ids),
    )

    loaded: dict[Path, dict[str, tuple]] = {
        cli_dir: load_summary_rows(cli_dir / "conversation_summaries.db"),
        desktop_dir: load_summary_rows(desktop_dir / "conversation_summaries.db"),
    }

    # Coleta field 15 (annotations) e títulos conhecidos para preservar/restaurar resumos
    known_f15: dict[str, bytes] = {}
    known_titles: dict[str, str] = {}
    for side_dir in (cli_dir, desktop_dir):
        for cid, row in loaded[side_dir].items():
            if row[idx["title"]] and cid not in known_titles:
                known_titles[cid] = row[idx["title"]]
            if cid not in known_f15:
                f15 = extract_f15(row[idx["raw_summary"]])
                if f15:
                    known_f15[cid] = f15

    for direction, src_dir, dst_dir, dst_app_data_dir, dst_ids in sides:
        dst_db = dst_dir / "conversation_summaries.db"
        if not dst_db.exists():
            continue
        src_rows = loaded[src_dir]
        dst_rows = loaded[dst_dir]

        for cid, src_row in sorted(src_rows.items()):
            if cid not in dst_ids:
                continue
            dst_row = dst_rows.get(cid)
            if dst_row is None:
                new_row = list(src_row)
                new_row[idx["app_data_dir"]] = dst_app_data_dir
                if new_row[idx["source"]] == CLI_SOURCE_NAME:
                    new_row[idx["source"]] = ""
                if not new_row[idx["title"]]:
                    ann_src = projected_annotations.get(dst_dir / "annotations" / f"{cid}.pbtxt", dst_dir / "annotations" / f"{cid}.pbtxt")
                    ann_title = parse_annotation_title(ann_src)
                    if ann_title:
                        new_row[idx["title"]] = ann_title
                if new_row[idx["title"]]:
                    known_titles.setdefault(cid, new_row[idx["title"]])
                san_raw, _ = sanitize_raw_summary(
                    new_row[idx["raw_summary"]],
                    fallback_title=new_row[idx["title"]] or known_titles.get(cid, ""),
                    fallback_f15=known_f15.get(cid),
                )
                new_row[idx["raw_summary"]] = san_raw
                new_tuple = tuple(new_row)
                dst_rows[cid] = new_tuple
                changes.append(SummaryChange(direction, dst_db, "insert", cid, new_tuple))
                continue

            src_title = src_row[idx["title"]] or ""
            dst_title = dst_row[idx["title"]] or ""
            src_mod = src_row[idx["last_modified_time"]] or ""
            dst_mod = dst_row[idx["last_modified_time"]] or ""
            src_steps = int(src_row[idx["step_count"]] or 0)
            dst_steps = int(dst_row[idx["step_count"]] or 0)

            if src_mod > dst_mod and src_steps >= dst_steps:
                merged_title = src_title or dst_title
                if not merged_title:
                    ann_src = projected_annotations.get(dst_dir / "annotations" / f"{cid}.pbtxt", dst_dir / "annotations" / f"{cid}.pbtxt")
                    merged_title = parse_annotation_title(ann_src)
                if merged_title:
                    known_titles.setdefault(cid, merged_title)
                san_raw, _ = sanitize_raw_summary(
                    src_row[idx["raw_summary"]],
                    fallback_title=merged_title or known_titles.get(cid, ""),
                    fallback_f15=known_f15.get(cid),
                )
                upd_values = (
                    merged_title,
                    src_row[idx["preview"]],
                    src_steps,
                    src_mod,
                    src_row[idx["workspace_uris"]],
                    src_row[idx["status"]],
                    src_row[idx["last_user_input_time"]],
                    src_row[idx["last_user_input_step_index"]],
                    san_raw,
                    src_row[idx["group_id"]],
                    cid,
                )
                updated = list(dst_row)
                updated[idx["title"]] = merged_title
                updated[idx["preview"]] = src_row[idx["preview"]]
                updated[idx["step_count"]] = src_steps
                updated[idx["last_modified_time"]] = src_mod
                updated[idx["workspace_uris"]] = src_row[idx["workspace_uris"]]
                updated[idx["status"]] = src_row[idx["status"]]
                updated[idx["last_user_input_time"]] = src_row[idx["last_user_input_time"]]
                updated[idx["last_user_input_step_index"]] = src_row[idx["last_user_input_step_index"]]
                updated[idx["raw_summary"]] = san_raw
                updated[idx["group_id"]] = src_row[idx["group_id"]]
                dst_rows[cid] = tuple(updated)
                changes.append(SummaryChange(direction, dst_db, "update", cid, upd_values))
            elif dst_title == "" and src_title != "":
                updated = list(dst_row)
                updated[idx["title"]] = src_title
                known_titles.setdefault(cid, src_title)
                dst_rows[cid] = tuple(updated)
                changes.append(SummaryChange(direction, dst_db, "title", cid, (src_title, cid)))

        # Backfill de títulos vazios a partir de annotations/<cid>.pbtxt
        for cid, dst_row in sorted(dst_rows.items()):
            if (dst_row[idx["title"]] or "") != "":
                continue
            ann_path = dst_dir / "annotations" / f"{cid}.pbtxt"
            ann_src = projected_annotations.get(ann_path, ann_path)
            ann_title = parse_annotation_title(ann_src)
            if ann_title:
                updated = list(dst_row)
                updated[idx["title"]] = ann_title
                known_titles.setdefault(cid, ann_title)
                dst_rows[cid] = tuple(updated)
                changes.append(SummaryChange("annotation->db", dst_db, "title", cid, (ann_title, cid)))

    # Higieniza source=CORTEX_TRAJECTORY_SOURCE_CLI e field 20==17 em ambos os bancos
    for label, side_dir in (("desktop", desktop_dir), ("cli", cli_dir)):
        side_db = side_dir / "conversation_summaries.db"
        if not side_db.exists():
            continue
        for cid, row in sorted(loaded[side_dir].items()):
            cur_source = row[idx["source"]] or ""
            cur_title = row[idx["title"]] or ""
            cur_raw = row[idx["raw_summary"]]
            ann_path = side_dir / "annotations" / f"{cid}.pbtxt"
            ann_src = projected_annotations.get(ann_path, ann_path)
            eff_title = cur_title or known_titles.get(cid, "") or parse_annotation_title(ann_src)
            if eff_title:
                known_titles.setdefault(cid, eff_title)
            new_source = "" if cur_source == CLI_SOURCE_NAME else cur_source
            san_raw, raw_changed = sanitize_raw_summary(
                cur_raw,
                fallback_title=eff_title,
                fallback_f15=known_f15.get(cid),
            )
            if new_source != cur_source or raw_changed:
                updated = list(row)
                updated[idx["source"]] = new_source
                updated[idx["title"]] = eff_title
                updated[idx["raw_summary"]] = san_raw
                loaded[side_dir][cid] = tuple(updated)
                changes.append(
                    SummaryChange(f"sanitize:{label}", side_db, "sanitize", cid, (eff_title, new_source, san_raw, cid))
                )

    return changes, known_titles, known_f15


def apply_summary_changes(changes: list[SummaryChange]) -> None:
    """Aplica alterações planejadas nos bancos conversation_summaries.db em transação."""
    by_db: dict[Path, list[SummaryChange]] = {}
    for ch in changes:
        by_db.setdefault(ch.dst_db, []).append(ch)

    cols = ", ".join(SUMMARY_COLUMNS)
    placeholders = ", ".join("?" for _ in SUMMARY_COLUMNS)
    insert_sql = f"INSERT OR IGNORE INTO conversation_summaries ({cols}) VALUES ({placeholders})"
    update_sql = (
        "UPDATE conversation_summaries SET "
        "title = ?, preview = ?, step_count = ?, last_modified_time = ?, "
        "workspace_uris = ?, status = ?, last_user_input_time = ?, "
        "last_user_input_step_index = ?, raw_summary = ?, group_id = ? "
        "WHERE conversation_id = ?"
    )
    title_sql = "UPDATE conversation_summaries SET title = ? WHERE conversation_id = ?"
    sanitize_sql = "UPDATE conversation_summaries SET title = ?, source = ?, raw_summary = ? WHERE conversation_id = ?"

    for db_path, db_changes in by_db.items():
        with closing(sqlite3.connect(str(db_path), timeout=10.0)) as con:
            with con:
                for ch in db_changes:
                    if ch.op == "insert":
                        con.execute(insert_sql, ch.values)
                    elif ch.op == "update":
                        con.execute(update_sql, ch.values)
                    elif ch.op == "title":
                        con.execute(title_sql, ch.values)
                    elif ch.op == "sanitize":
                        con.execute(sanitize_sql, ch.values)


DEFAULT_EXCLUDED_ROOTS: tuple[Path, ...] = (
    Path("/tmp"),
    Path("/var/tmp"),
    Path("/run"),
    Path("/proc"),
    Path("/sys"),
    Path("/dev"),
)


def _write_json_atomic(dst: Path, payload: dict) -> None:
    """Grava JSON formatado atomicamente preservando permissões básicas."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.with_name(f".{dst.name}.tmp")
    data = (json.dumps(payload, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    try:
        tmp.write_bytes(data)
        os.replace(tmp, dst)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def _resource_uri(entry: dict) -> str:
    if not isinstance(entry, dict):
        return ""
    git_folder = entry.get("gitFolder")
    if isinstance(git_folder, dict):
        return str(git_folder.get("folderUri") or "")
    return str(entry.get("folderUri") or "")


def _uri_to_path(uri: str) -> Path | None:
    if not uri or not uri.startswith("file://"):
        return None
    parsed = urllib.parse.urlparse(uri)
    if parsed.scheme != "file" or not parsed.path:
        return None
    return Path(urllib.parse.unquote(parsed.path))


def _canonical_uri(uri: str) -> str:
    p = _uri_to_path(uri)
    if p is None:
        return uri
    try:
        return p.resolve().as_uri()
    except OSError:
        return uri


def _is_valid_git_repo(path: Path) -> bool:
    """Retorna True se path for um repositório git ou worktree válido."""
    dot_git = path / ".git"
    if dot_git.is_dir():
        return True
    if dot_git.is_file():
        try:
            first_line = dot_git.read_text(encoding="utf-8", errors="replace").splitlines()[0].strip()
        except (OSError, IndexError):
            return False
        if first_line.lower().startswith("gitdir:"):
            target = first_line.split(":", 1)[1].strip()
            resolved = (path / target).resolve() if not os.path.isabs(target) else Path(target)
            return resolved.is_dir()
    return False


def _load_other_project_roots(projects_dir: Path) -> list[Path]:
    """Coleta diretórios já vinculados a outros projetos (exceto default-cli-project)."""
    roots: list[Path] = []
    if not projects_dir.is_dir():
        return roots
    for jf in sorted(projects_dir.glob("*.json")):
        if jf.name == "default-cli-project.json":
            continue
        try:
            data = json.loads(jf.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(data, dict):
            continue
        for entry in data.get("projectResources", {}).get("resources", []) or []:
            p = _uri_to_path(_resource_uri(entry))
            if p is not None:
                try:
                    roots.append(p.resolve())
                except OSError:
                    pass
    return roots


def _is_eligible_cli_workspace(
    path: Path,
    home_dir: Path,
    other_project_roots: list[Path],
    excluded_roots: tuple[Path, ...],
) -> bool:
    """Verifica se um diretório de workspace CLI deve ser vinculado ao CLI Project."""
    if not path.is_dir():
        return False
    try:
        resolved = path.resolve()
    except OSError:
        return False

    if resolved == home_dir or resolved == Path("/"):
        return False

    for root in excluded_roots:
        if resolved == root or root in resolved.parents:
            return False

    downloads = home_dir / "Downloads"
    if resolved == downloads or downloads in resolved.parents:
        return False

    try:
        rel = resolved.relative_to(home_dir)
        if rel.parts and rel.parts[0].startswith("."):
            return False
    except ValueError:
        pass

    for other in other_project_roots:
        if resolved == other or other in resolved.parents:
            return False

    return True


def _discover_cli_workspaces(
    cli_dir: Path,
    desktop_dir: Path,
    home_dir: Path,
    other_project_roots: list[Path],
    excluded_roots: tuple[Path, ...],
) -> list[Path]:
    """Descobre diretórios de projetos usados em sessões CLI (DBs e history.jsonl)."""
    seen_order: dict[Path, str] = {}

    for side_dir in (cli_dir, desktop_dir):
        db_path = side_dir / "conversation_summaries.db"
        if not db_path.exists():
            continue
        try:
            with closing(open_sqlite_readonly(db_path, timeout=5.0)) as con:
                rows = con.execute(
                    "SELECT workspace_uris, last_modified_time FROM conversation_summaries "
                    "WHERE project_id = 'default-cli-project' AND parent_conversation_id = ''"
                ).fetchall()
        except sqlite3.Error:
            continue
        for ws_raw, mod_time in rows:
            try:
                uris = json.loads(ws_raw or "[]")
            except json.JSONDecodeError:
                continue
            if not isinstance(uris, list):
                continue
            for uri in uris:
                if not isinstance(uri, str):
                    continue
                p = _uri_to_path(uri)
                if p is None or not _is_eligible_cli_workspace(p, home_dir, other_project_roots, excluded_roots):
                    continue
                rp = p.resolve()
                ts = str(mod_time or "")
                if rp not in seen_order or ts > seen_order[rp]:
                    seen_order[rp] = ts

    hist_path = cli_dir / "history.jsonl"
    if hist_path.is_file():
        try:
            lines = hist_path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            lines = []
        for line in lines:
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(obj, dict):
                continue
            ws = obj.get("workspace")
            if not isinstance(ws, str) or not ws:
                continue
            p = Path(ws)
            if not _is_eligible_cli_workspace(p, home_dir, other_project_roots, excluded_roots):
                continue
            rp = p.resolve()
            ts = str(obj.get("timestamp") or "")
            if rp not in seen_order or ts > seen_order[rp]:
                seen_order[rp] = ts

    return [p for p, _ in sorted(seen_order.items(), key=lambda kv: kv[1], reverse=True)]


def _resource_entry_for_path(path: Path) -> dict:
    uri = path.resolve().as_uri()
    if _is_valid_git_repo(path):
        return {"gitFolder": {"folderUri": uri, "allowWrite": True}}
    return {"folderUri": uri}


def sync_cli_project_resources(
    paths: Paths,
    dry_run: bool = False,
    home_dir: Path | None = None,
    excluded_roots: tuple[Path, ...] | None = None,
) -> list[str]:
    """Mantém default-cli-project.json atualizado e protegido entre trocas de conta.

    - Se default-cli-project.json for apagado ou resetado (projectResources vazio)
      por troca de conta ou atualização do CLI, restaura os recursos salvos no
      arquivo de estado persistente.
    - Descobre novos workspaces de projetos abertos no agy CLI e adiciona ao
      CLI Project (gitFolder com allowWrite=true ou folderUri).
    - Respeita adições/remoções manuais feitas pelo usuário na interface.
    """
    if paths.projects_dir is None:
        return []

    eff_home = (home_dir or Path.home()).resolve()
    eff_excluded = DEFAULT_EXCLUDED_ROOTS if excluded_roots is None else excluded_roots

    project_file = paths.projects_dir / "default-cli-project.json"
    state_file = paths.cli_project_state_file

    proj_data: dict = {"id": "default-cli-project", "name": "CLI Project", "projectResources": {}}
    proj_file_valid = False
    if project_file.is_file():
        try:
            loaded = json.loads(project_file.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                proj_data = loaded
                proj_data.setdefault("id", "default-cli-project")
                proj_data.setdefault("name", "CLI Project")
                proj_file_valid = True
        except (OSError, json.JSONDecodeError):
            pass

    raw_resources = proj_data.get("projectResources", {})
    current_resources: list[dict] = (
        list(raw_resources.get("resources") or []) if isinstance(raw_resources, dict) else []
    )

    state_existed = False
    saved_resources: list[dict] = []
    orig_seen_uris: set[str] = set()
    if state_file is not None and state_file.is_file():
        try:
            st = json.loads(state_file.read_text(encoding="utf-8"))
            if isinstance(st, dict):
                state_existed = True
                saved_resources = list(st.get("resources") or [])
                orig_seen_uris = {str(u) for u in (st.get("seen_uris") or []) if u}
        except (OSError, json.JSONDecodeError):
            pass

    other_roots = _load_other_project_roots(paths.projects_dir)
    discovered_paths = _discover_cli_workspaces(
        paths.cli_dir,
        paths.desktop_dir,
        eff_home,
        other_roots,
        eff_excluded,
    )

    actions: list[str] = []
    project_changed = False

    if not current_resources and saved_resources:
        effective_resources = list(saved_resources)
        project_changed = True
        actions.append(
            f"[project:restore] default-cli-project.json ({len(effective_resources)} recurso(s))"
        )
    else:
        effective_resources = list(current_resources)

    current_uris = {
        _canonical_uri(_resource_uri(r))
        for r in effective_resources
        if _resource_uri(r)
    }
    seen_uris = set(orig_seen_uris) | current_uris

    if not state_existed and effective_resources:
        # Primeira inicialização com lista curada existente: marca histórico antigo como já visto
        # para não reimportar repositórios antigos automaticamente.
        for p in discovered_paths:
            seen_uris.add(p.resolve().as_uri())
    else:
        for p in discovered_paths:
            uri = p.resolve().as_uri()
            if uri in current_uris or uri in seen_uris:
                continue
            effective_resources.append(_resource_entry_for_path(p))
            current_uris.add(uri)
            seen_uris.add(uri)
            project_changed = True
            actions.append(f"[project:add] default-cli-project.json {p}")

    if project_changed or (not proj_file_valid and effective_resources):
        proj_data["projectResources"] = {"resources": effective_resources} if effective_resources else {}
        if not dry_run:
            _write_json_atomic(project_file, proj_data)

    state_changed = (
        state_file is not None
        and (
            not state_existed
            or effective_resources != saved_resources
            or seen_uris != orig_seen_uris
        )
    )
    if state_changed and state_file is not None:
        if not dry_run:
            _write_json_atomic(
                state_file,
                {
                    "resources": effective_resources,
                    "seen_uris": sorted(seen_uris),
                },
            )
        if not actions:
            actions.append(f"[project:state] {state_file.name} ({len(effective_resources)} recurso(s))")

    return actions


def sync(paths: Paths = DEFAULT_PATHS, dry_run: bool = False, now: float | None = None) -> list[str]:
    """Executa uma rodada completa de sincronização bidirecional."""
    now = time.time() if now is None else now

    db_actions, skipped = plan_db_actions(paths.cli_dir, paths.desktop_dir, now)
    pb_actions = plan_pb_actions(paths.cli_dir, paths.desktop_dir, now)
    ann_actions = plan_annotation_actions(paths.cli_dir, paths.desktop_dir)
    brain_actions = plan_brain_actions(paths.cli_dir, paths.desktop_dir, now)

    cli_disk_ids = disk_conversation_ids(paths.cli_dir)
    desk_disk_ids = disk_conversation_ids(paths.desktop_dir)
    if dry_run:
        for act in db_actions:
            if act.kind == "nova":
                if act.direction == "cli->desktop":
                    desk_disk_ids.add(act.src.stem)
                else:
                    cli_disk_ids.add(act.src.stem)
        for act in pb_actions:
            if act.kind == "nova":
                if act.direction == "cli->desktop":
                    desk_disk_ids.add(act.src.stem)
                else:
                    cli_disk_ids.add(act.src.stem)
    else:
        # Primeiro copia arquivos em disco para refletir os IDs reais antes dos summaries.
        if db_actions or pb_actions or ann_actions or brain_actions:
            backup_metadata(paths)

        for act in db_actions:
            norm_desk = act.direction == "cli->desktop"
            if act.kind == "nova":
                copy_sqlite_new(act.src, act.dst, act.src_mtime, normalize_desktop_source=norm_desk)
            else:
                copy_sqlite_inplace(act.src, act.dst, act.src_mtime, normalize_desktop_source=norm_desk)

        for act in pb_actions + ann_actions + brain_actions:
            write_bytes_atomic(act.dst, act.src.read_bytes(), act.src_mtime)

        cli_disk_ids = disk_conversation_ids(paths.cli_dir)
        desk_disk_ids = disk_conversation_ids(paths.desktop_dir)

    projected_annotations = {act.dst: act.src for act in ann_actions} if dry_run else {}
    summary_changes, known_titles, known_f15 = plan_summary_changes(
        paths.cli_dir,
        paths.desktop_dir,
        cli_disk_ids,
        desk_disk_ids,
        projected_annotations,
    )

    if not dry_run and summary_changes:
        if not (db_actions or pb_actions or ann_actions or brain_actions):
            backup_metadata(paths)
        apply_summary_changes(summary_changes)

    proto_sanitized = sanitize_hub_summaries_proto(
        paths.desktop_dir,
        known_titles,
        known_f15,
        dry_run=dry_run,
    )

    project_actions = sync_cli_project_resources(paths, dry_run=dry_run)

    actions: list[str] = []
    for act in db_actions:
        actions.append(f"[{act.kind}] {act.direction} conversations/{act.src.name}")
    for act in pb_actions:
        actions.append(f"[{act.kind}] {act.direction} conversations/{act.src.name}")
    for act in ann_actions:
        actions.append(f"[{act.kind}] {act.direction} annotations/{act.src.name}")
    for act in brain_actions:
        rel = act.dst.relative_to((paths.desktop_dir if act.direction == "cli->desktop" else paths.cli_dir) / "brain")
        actions.append(f"[{act.kind}] {act.direction} brain/{rel}")
    for ch in summary_changes:
        actions.append(f"[summary:{ch.op}] {ch.direction} {ch.conversation_id[:8]}…")
    if proto_sanitized:
        actions.append(f"[proto:sanitize] desktop agyhub_summaries_proto.pb ({proto_sanitized} registro(s))")
    actions.extend(project_actions)

    for msg in skipped + actions:
        log(msg)
    return actions


def main() -> None:
    dry_run = "--dry-run" in sys.argv
    DEFAULT_PATHS.lock_file.parent.mkdir(parents=True, exist_ok=True)
    with open(DEFAULT_PATHS.lock_file, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        actions = sync(dry_run=dry_run)
    if not actions:
        log("Já sincronizado: agy CLI e Antigravity Desktop estão espelhados.")
    elif dry_run:
        log(f"{len(actions)} mudança(s) (dry-run, nada gravado).")


if __name__ == "__main__":
    main()
