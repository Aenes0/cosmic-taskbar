#!/usr/bin/env python3
"""Repara offline o cache de resumos do Antigravity Desktop e reinicia o app.

Remove a marcação CORTEX_TRAJECTORY_SOURCE_CLI (field 20 == 17) que oculta
conversas na barra lateral do Antigravity Desktop, garantindo que nenhum
processo com cache antigo em memória sobrescreva agyhub_summaries_proto.pb.
"""
from __future__ import annotations

import glob
import os
import signal
import sqlite3
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sincronizar_sessoes as mod

DESK_DIR = Path.home() / ".gemini/antigravity"
CLI_DIR = Path.home() / ".gemini/antigravity-cli"
PROTO_PATH = DESK_DIR / "agyhub_summaries_proto.pb"
DESK_DB = DESK_DIR / "conversation_summaries.db"
CLI_DB = CLI_DIR / "conversation_summaries.db"
ANN_DIR = DESK_DIR / "annotations"
APP_BIN = Path.home() / ".local/share/antigravity/antigravity"
LOG_PATH = Path.home() / "antigravity-migracao/reparar_desktop.log"


def log(msg: str) -> None:
    line = f"[{time.strftime('%Y-%m-%d %H:%M:%S')}] {msg}"
    print(line, flush=True)
    with open(LOG_PATH, "a", encoding="utf-8") as f:
        f.write(line + "\n")


def find_pids(pattern: str) -> list[int]:
    out = subprocess.run(
        ["pgrep", "-f", pattern],
        capture_output=True,
        text=True,
        check=False,
    )
    pids = []
    my_pid = os.getpid()
    for tok in out.stdout.split():
        try:
            pid = int(tok)
            if pid != my_pid:
                pids.append(pid)
        except ValueError:
            pass
    return pids


def terminate_and_wait(pattern: str, label: str, timeout: float = 10.0) -> None:
    pids = find_pids(pattern)
    if not pids:
        log(f"Nenhum processo {label} em execução.")
        return
    log(f"Encerrando {label} (PIDs: {pids})...")
    for pid in pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    deadline = time.time() + timeout
    while time.time() < deadline:
        alive = []
        for pid in pids:
            try:
                os.kill(pid, 0)
                alive.append(pid)
            except ProcessLookupError:
                pass
        if not alive:
            log(f"{label} encerrado com sucesso.")
            return
        time.sleep(0.2)
    log(f"Aviso: {label} ainda vivo após {timeout}s: {alive}")


def sanitize_all_stores() -> tuple[int, int, int]:
    """Higieniza conversations/*.db, conversation_summaries.db e agyhub_summaries_proto.pb."""
    # 1. Normaliza trajectory_meta.source=17 -> 1 no Desktop
    db_norm = 0
    for p_str in sorted(glob.glob(str(DESK_DIR / "conversations" / "*.db"))):
        p = Path(p_str)
        st = p.stat()
        try:
            con = sqlite3.connect(str(p), timeout=5.0)
            has_tbl = con.execute(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='trajectory_meta'"
            ).fetchone()
            if has_tbl:
                cnt = con.execute("SELECT COUNT(*) FROM trajectory_meta WHERE source = 17").fetchone()[0]
                if cnt > 0:
                    con.execute("UPDATE trajectory_meta SET source = 1 WHERE source = 17")
                    con.commit()
                    try:
                        con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
                    except sqlite3.Error:
                        pass
                    db_norm += 1
            con.close()
            if db_norm:
                os.utime(p, (st.st_atime, st.st_mtime))
        except sqlite3.Error as e:
            log(f"Aviso em {p.name}: {e}")

    # 2. Coleta títulos e field 15 conhecidos
    known_titles: dict[str, str] = {}
    known_f15: dict[str, bytes] = {}
    for db_p in (CLI_DB, DESK_DB):
        if not db_p.exists():
            continue
        with sqlite3.connect(str(db_p), timeout=10.0) as con:
            for cid, title, raw in con.execute(
                "SELECT conversation_id, title, raw_summary FROM conversation_summaries"
            ):
                if title and cid not in known_titles:
                    known_titles[cid] = title
                if cid not in known_f15:
                    f15 = mod.extract_f15(raw)
                    if f15:
                        known_f15[cid] = f15

    if ANN_DIR.is_dir():
        for ann in ANN_DIR.glob("*.pbtxt"):
            cid = ann.stem
            if cid not in known_titles:
                t = mod.parse_annotation_title(ann)
                if t:
                    known_titles[cid] = t

    # 3. Higieniza conversation_summaries.db (Desktop e CLI)
    sum_fixed = 0
    for db_p in (DESK_DB, CLI_DB):
        if not db_p.exists():
            continue
        with sqlite3.connect(str(db_p), timeout=10.0) as con:
            rows = con.execute(
                "SELECT conversation_id, title, source, raw_summary FROM conversation_summaries"
            ).fetchall()
            with con:
                for cid, title, source, raw in rows:
                    eff_title = title or known_titles.get(cid, "")
                    new_source = "" if source == mod.CLI_SOURCE_NAME else source
                    san_raw, raw_ch = mod.sanitize_raw_summary(
                        raw,
                        fallback_title=eff_title,
                        fallback_f15=known_f15.get(cid),
                    )
                    if new_source != source or eff_title != title or raw_ch:
                        con.execute(
                            "UPDATE conversation_summaries SET title = ?, source = ?, raw_summary = ? WHERE conversation_id = ?",
                            (eff_title, new_source, san_raw, cid),
                        )
                        sum_fixed += 1

    # 4. Higieniza agyhub_summaries_proto.pb atomicamente
    proto_fixed = mod.sanitize_hub_summaries_proto(DESK_DIR, known_titles, known_f15, dry_run=False)
    return db_norm, sum_fixed, proto_fixed


def count_proto_cli_entries() -> int:
    if not PROTO_PATH.exists():
        return 0
    data = PROTO_PATH.read_bytes()
    c = 0
    for fn, wt, val, _ in mod._iter_raw_fields(data):
        if fn == 1 and wt == 2:
            ef = dict((f, v) for f, _, v, _ in mod._iter_raw_fields(val))
            for sf, sw, sv, _ in mod._iter_raw_fields(ef[2]):
                if sf == 20 and sw == 0 and sv == 17:
                    c += 1
                    break
    return c


def main() -> None:
    delay = float(sys.argv[1]) if len(sys.argv) > 1 else 0.0
    if delay > 0:
        log(f"Aguardando {delay:.1f}s antes de reiniciar o Antigravity Desktop...")
        time.sleep(delay)

    log("=== Iniciando reparo offline do histórico do Antigravity Desktop ===")
    subprocess.run(
        ["systemctl", "--user", "stop", "antigravity-sync-sessoes.path", "antigravity-sync-sessoes.timer", "antigravity-sync-sessoes.service"],
        check=False,
    )

    # 1. Encerra Antigravity Desktop e seu language_server
    terminate_and_wait(r"/\.local/share/antigravity/antigravity", "Antigravity Desktop", timeout=10.0)
    terminate_and_wait(r"/\.local/share/antigravity/resources/bin/language_server", "Desktop language_server", timeout=10.0)

    # 2. Higieniza todos os bancos e agyhub_summaries_proto.pb enquanto o Desktop está parado
    db_norm, sum_fixed, proto_fixed = sanitize_all_stores()
    log(f"Passo 1 concluído: convo_dbs={db_norm}, summaries={sum_fixed}, proto={proto_fixed}, cli_restantes={count_proto_cli_entries()}")

    # 3. Reinicia processos agy --hub (do Antigravity IDE) para descartarem o cache antigo em RAM
    #    e recarregarem o agyhub_summaries_proto.pb limpo
    terminate_and_wait(r"/\.gemini/bin/agy --hub.*--app_data_dir=antigravity", "agy --hub (IDE)", timeout=5.0)
    time.sleep(0.5)

    # 4. Verifica se algum agy --hub gravou cache antigo ao sair e higieniza novamente se preciso
    if count_proto_cli_entries() > 0:
        db_norm2, sum_fixed2, proto_fixed2 = sanitize_all_stores()
        log(f"Passo 2 (pós-IDE): convo_dbs={db_norm2}, summaries={sum_fixed2}, proto={proto_fixed2}, cli_restantes={count_proto_cli_entries()}")

    # 5. Reativa sincronização contínua
    subprocess.run(
        ["systemctl", "--user", "start", "antigravity-sync-sessoes.path", "antigravity-sync-sessoes.timer"],
        check=False,
    )

    # 6. Relança Antigravity Desktop
    log(f"Relançando {APP_BIN}...")
    subprocess.Popen(
        [str(APP_BIN)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    time.sleep(3.0)
    log(f"Verificação final pós-relançamento: cli_restantes_no_proto={count_proto_cli_entries()}")
    log("=== Reparo concluído ===")


if __name__ == "__main__":
    main()
