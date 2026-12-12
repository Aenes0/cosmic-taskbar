#!/usr/bin/env python3
"""Mantém o histórico do Code tab do Claude Desktop igual em todas as contas (2 ou mais).

Cada conta guarda os metadados das sessões em
  claude-code-sessions/<accountId>/<orgId>/local_<id>.json
e os transcritos ficam num lugar comum, ~/.claude/projects/*/<cliSessionId>.jsonl,
por isso basta espelhar os local_*.json: o resultado é a união de todas as contas.

- Sessão que só existe numa conta: é copiada para as outras.
- Sessão que existe em várias com conteúdo diferente: vence o arquivo mais recente
  (mtime), então título, arquivamento etc. também propagam.
- Sessão apagada numa conta depois de já estar em todas: as cópias das outras vão para
  ~/claude-migracao/backup-sessoes/removidas/ (nunca é apagada de vez).
- Campos ligados à conta (Remote Control, conectores remotos, preset de ambiente)
  não são copiados: ficam os da conta de destino.
- Backup .tar.gz antes de escrever (no máximo 1 por hora, guarda os 20 últimos).
- Escrita atômica; arquivo gravado pela metade pelo app é ignorado nessa rodada.

Conta nova entra sozinha: basta existir a pasta dela (o app cria no primeiro login).
Roda sozinho pelo systemd (claude-sync-contas.path/.timer). Manual:
  sincronizar_contas.py [--dry-run]
"""
import fcntl
import json
import os
import shutil
import sys
import tarfile
import time
from dataclasses import dataclass
from pathlib import Path

CLAUDE_DIR = Path.home() / ".var/app/com.anthropic.ClaudeDesktop/config/Claude"
MIGRACAO_DIR = Path.home() / "claude-migracao"
BACKUPS_KEPT = 20
BACKUP_MIN_INTERVAL_SECONDS = 3600
DELETE_GRACE_SECONDS = 2

# Campos que pertencem à conta em que a sessão vive, não à conversa.
ACCOUNT_FIELDS = (
    "bridgeSessionIds",
    "remoteControlAutoEligible",
    "remoteControlUserEnabled",
    "steeredByRemoteClient",
    "remoteMcpServersConfig",
    "enabledMcpTools",
    "envScopeId",
    "startedFromEnvironmentId",
)


@dataclass(frozen=True)
class Paths:
    sessions: Path
    backups: Path
    state: Path


DEFAULT_PATHS = Paths(
    sessions=CLAUDE_DIR / "claude-code-sessions",
    backups=MIGRACAO_DIR / "backup-sessoes",
    state=MIGRACAO_DIR / "sincronizar_contas.estado.json",
)


@dataclass(frozen=True)
class Entry:
    path: Path
    data: dict
    mtime: float


def log(msg: str) -> None:
    print(msg, flush=True)


def account_dirs(sessions: Path) -> list[Path]:
    """Pastas conta/org espelhadas: as que têm sessões e a pasta única de conta ainda sem sessões."""
    all_dirs = sorted(d for d in sessions.glob("*/*") if d.is_dir())
    # O app cria pastas conta/org só com scheduled-tasks.json (outra org da conta);
    # sem sessões, essas não entram no espelhamento.
    chosen = [d for d in all_dirs if any(d.glob("local_*.json"))]
    with_sessions = {d.parent for d in chosen}
    for account in sorted({d.parent for d in all_dirs} - with_sessions):
        orgs = [d for d in all_dirs if d.parent == account]
        if len(orgs) == 1:  # conta nova: único destino possível para receber o histórico
            chosen.append(orgs[0])
    chosen.sort()
    if len(chosen) < 2:
        sys.exit(f"Esperava 2 ou mais pastas conta/org em {sessions}, achei {len(chosen)}: {chosen}")
    return chosen


def dir_key(sessions: Path, folder: Path) -> str:
    return str(folder.relative_to(sessions))


def read_entries(folder: Path) -> tuple[set[str], dict[str, Entry]]:
    """Nomes presentes no disco e os que deu para ler (JSON válido)."""
    names, entries = set(), {}
    for path in folder.glob("local_*.json"):
        names.add(path.name)
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            entries[path.name] = Entry(path, data, path.stat().st_mtime)
        except (OSError, json.JSONDecodeError) as exc:
            log(f"[ignorado] {path.name}: ilegível nesta rodada ({exc.__class__.__name__})")
    return names, entries


def conversation(data: dict) -> dict:
    return {k: v for k, v in data.items() if k not in ACCOUNT_FIELDS}


def account_defaults(entries: dict[str, Entry]) -> dict:
    """Campos de conta tirados da sessão mais recente da própria conta."""
    newest = max(entries.values(), key=lambda e: e.data.get("lastActivityAt") or 0, default=None)
    base = newest.data if newest else {}
    defaults = {k: base[k] for k in ("remoteMcpServersConfig", "enabledMcpTools") if k in base}
    defaults.update(
        envScopeId="builtin_local",
        startedFromEnvironmentId=None,
        remoteControlAutoEligible=False,
        steeredByRemoteClient=False,
    )
    return defaults


def adapt(source: dict, account_fields_from: dict) -> dict:
    """Nova sessão: conversa da origem + campos de conta do destino."""
    result = conversation(source)
    result.update({k: account_fields_from[k] for k in ACCOUNT_FIELDS if k in account_fields_from})
    return result


def write_atomic(path: Path, data: dict, mtime: float) -> None:
    tmp = path.with_name(f".{path.name}.tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    os.utime(tmp, (mtime, mtime))
    os.replace(tmp, path)


def load_state(paths: Paths) -> tuple[set[str], set[str] | None]:
    """Sessões que estavam em todas as contas e as pastas vigentes na gravação (None: estado antigo)."""
    try:
        data = json.loads(paths.state.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return set(), None
    accounts = data.get("accounts")
    return set(data.get("synced", [])), set(accounts) if accounts is not None else None


def save_state(paths: Paths, synced: set[str], accounts: set[str]) -> None:
    paths.state.parent.mkdir(parents=True, exist_ok=True)
    tmp = paths.state.with_name(f".{paths.state.name}.tmp")
    tmp.write_text(json.dumps({"accounts": sorted(accounts), "synced": sorted(synced)}, indent=2), encoding="utf-8")
    os.replace(tmp, paths.state)


def backup(paths: Paths) -> None:
    paths.backups.mkdir(parents=True, exist_ok=True)
    existing = sorted(paths.backups.glob("*.tar.gz"), key=lambda p: p.stat().st_mtime)
    if existing and time.time() - existing[-1].stat().st_mtime < BACKUP_MIN_INTERVAL_SECONDS:
        return
    target = paths.backups / f"{time.strftime('%Y%m%d-%H%M%S')}.tar.gz"
    with tarfile.open(target, "w:gz") as tar:
        tar.add(paths.sessions, arcname=paths.sessions.name)
    log(f"Backup: {target}")
    for old in (existing + [target])[:-BACKUPS_KEPT]:
        old.unlink()


def plan_deletions(dirs, keys, names, synced, known) -> list[Path]:
    """Sessões que já estavam em todas as contas e sumiram de uma delas.

    Só conta como exclusão a falta numa pasta que já existia na última gravação do estado:
    conta nova (ou estado antigo, sem lista de contas) ainda não recebeu as sessões.
    """
    candidates = []
    for here in range(len(dirs)):
        if known is None or keys[here] not in known:
            continue
        for name in synced - names[here]:
            gone = dirs[here] / name
            candidates.extend((gone, dirs[o] / name) for o in range(len(dirs)) if o != here and name in names[o])
    if candidates:
        time.sleep(DELETE_GRACE_SECONDS)  # o app pode estar regravando o arquivo
    deleted = []
    for gone, other in candidates:
        if not gone.exists() and other.exists() and other not in deleted:
            deleted.append(other)
    return deleted


def plan_writes(dirs, names, entries, deleted) -> list[tuple[Path, dict, float, str]]:
    writes = []
    live = [{n: e for n, e in per.items() if e.path not in deleted} for per in entries]
    defaults = [account_defaults(per) for per in entries]
    for name in sorted({n for per in live for n in per}):
        winner = max((per[name] for per in live if name in per), key=lambda e: e.mtime)
        for dst, folder in enumerate(dirs):
            target = folder / name
            if target in deleted or winner.path == target:
                continue
            existing = live[dst].get(name)
            if existing is None:
                if name not in names[dst]:  # ausente de fato, não só ilegível
                    writes.append((target, adapt(winner.data, defaults[dst]), winner.mtime, "nova"))
            elif winner.mtime > existing.mtime and conversation(winner.data) != conversation(existing.data):
                writes.append((target, adapt(winner.data, existing.data), winner.mtime, "atualizada"))
    return writes


def sync(paths: Paths = DEFAULT_PATHS, dry_run: bool = False) -> list[str]:
    dirs = account_dirs(paths.sessions)
    read = [read_entries(d) for d in dirs]
    names = [r[0] for r in read]
    entries = [r[1] for r in read]
    synced, known = load_state(paths)

    keys = [dir_key(paths.sessions, d) for d in dirs]
    deleted = plan_deletions(dirs, keys, names, synced, known)
    writes = plan_writes(dirs, names, entries, set(deleted))
    actions = [f"[removida] conta {p.parent.parent.name[:8]}…: {p.name}" for p in deleted]
    actions += [f"[{kind}] conta {t.parent.parent.name[:8]}…: {d.get('title', t.name)}" for t, d, _, kind in writes]
    for action in actions:
        log(action)
    if dry_run:
        return actions

    if actions:
        backup(paths)
    trash = paths.backups / "removidas" / time.strftime("%Y%m%d-%H%M%S")
    for path in deleted:
        trash.mkdir(parents=True, exist_ok=True)
        shutil.move(str(path), trash / path.name)
    for target, data, mtime, _ in writes:
        write_atomic(target, data, mtime)

    on_disk = [{p.name for p in d.glob("local_*.json")} for d in dirs]
    save_state(paths, set.intersection(*on_disk), set(keys))
    return actions


def main() -> None:
    dry_run = "--dry-run" in sys.argv
    lock_path = MIGRACAO_DIR / ".sincronizar_contas.lock"
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    with open(lock_path, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        actions = sync(dry_run=dry_run)
    if not actions:
        log("Já sincronizado: todas as contas têm o mesmo histórico.")
    elif dry_run:
        log(f"{len(actions)} mudança(s) (dry-run, nada gravado).")


if __name__ == "__main__":
    main()
