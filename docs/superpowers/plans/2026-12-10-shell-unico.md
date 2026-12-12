# cosmic-taskbar: shell único — Plano de implementação

> **Para agentes:** SUB-SKILL OBRIGATÓRIA: superpowers:subagent-driven-development (conduzida pelo controlador da
> frente, conforme `~/.claude/docs/fabrica/protocolo-controlador.md`). Passos com `- [ ]`. **Ninguém commita.**
> Cada task termina com os arquivos no working tree e a verificação verde.

**Objetivo:** trocar os ~19 processos da barra por um processo residente (`cosmic-taskbar shell`), sempre quente e
com prioridade de sistema, dono de toda superfície que a pessoa toca e de todos os serviços de fundo, com applets
finos por monitor — sem fork do COSMIC.

**Arquitetura:** o shell é **um** `cosmic::Application` multi-janela que hospeda as "apps" de hoje como *partes*
(`TaskbarPopups`, `StartMenu`, `Panels`, `SwitcherApp`), no padrão que `central/panels` e `central/corner` já usam
(`App::hosted(core.clone())` + `lift`). Serviços de fundo (clipboard, notificações, Logitech, lista de janelas,
sensores, índice de apps) rodam em threads supervisionadas (`catch_unwind` + reinício). Applets e atalhos falam com
o shell por **um socket Unix persistente por cliente**, com quadros numerados (socket activation do systemd);
`hover` é "o mais recente vence", comandos discretos nunca se perdem. A migração é incremental: cada onda move uma
peça e a barra continua funcionando.

**Stack:** Rust 2024, libcosmic (época 1.12, `be7937d`), iced multi-janela, cctk/sctk (`c0cff4d`/0.20.0), tokio,
zbus, calloop, serde_json, systemd (unidades de usuário). Crate único `cosmic-taskbar`. Sem dependência nova.

**Spec:** `docs/superpowers/specs/2026-12-10-shell-unico-design.md` (ler inteira; este plano argumenta a partir dela).

## Restrições globais

- **Base:** branch `main` **com as mudanças não commitadas** (`src/switcher/wayland.rs` com o guardião, `install.sh`,
  `scripts/`). Um `git worktree` novo não as levaria: o Diretor decide com o usuário (G0) entre trabalhar no checkout
  principal ou o usuário commitar a base antes. `<WT>` abaixo = diretório de trabalho escolhido
  (padrão `/home/alexandre/Projetos/cosmic-taskbar`).
- **Ninguém commita** (`git commit/push/stash/reset` proibidos). Trabalhadores e controladores não fazem `fetch/pull`.
- **cargo só existe no host.** Comandos deste plano:
  - `BUILD` = `flatpak-spawn --host sh -c 'cd <WT> && cargo build --release 2>&1 | tail -3'`
  - `SUITE` = `flatpak-spawn --host sh -c 'cd <WT> && cargo test --release 2>&1 | grep -E "^test result|FAILED|^error" | tail -5'`
  - `TESTE <filtro>` = `flatpak-spawn --host sh -c 'cd <WT> && cargo test --release <filtro> 2>&1 | tail -8'`
- **Linha de base:** `SUITE` → 1119 passed, 0 failed, 5 ignored. Cada task fecha com **contagem anterior + N novos
  − removidos declarados, 0 falhas**. Teste removido só quando o código que ele cobria foi apagado pela task, e o
  relatório lista cada um.
- **Jogo:** antes de qualquer `BUILD`/`SUITE`/teste de carga, `flatpak-spawn --host pgrep -fa 'GTA|proton|wine'`
  (`painel.py` e `portwatch` não contam). Jogo aberto → parar e avisar. Teste de carga e instalação ao vivo **só com
  o jogo fechado e com OK do usuário**.
- **COSMIC original:** nenhum fork/patch de `cosmic-comp`, `cosmic-panel`, `cosmic-settings`. Nada que exija sudo a
  cada atualização do COSMIC nem sobrescreva arquivo de pacote (um drop-in instalado uma vez é aceitável, com OK).
- **IDs dos applets não mudam:** `io.github.Aenes0.CosmicStart`, `io.github.Aenes0.CosmicTaskbar`,
  `io.github.Aenes0.CosmicCentral.Corner`, `io.github.Aenes0.CosmicCentral.Monitor`.
- **Visual e recursos não mudam**, exceto a seção "Abertos" do menu (contêiner do cartão passa a ser o da barra; OK
  do usuário na spec). Toda task que põe uma parte no shell compara print antes/depois (`extras/bin/print-preview`).
- **Fora de escopo:** `greeter/`, `extras/` (salvo instalação), `src/control_panel/` (salvo nomes de unidade, Task 50).
- **Valores da spec (literais):** atraso de hover **280 ms**; metas p95 sob carga: prévia **≤ 150 ms** além do atraso,
  menu de contexto **≤ 100 ms**, Super → Iniciar **≤ 120 ms**, clique → janela ativa **≤ 100 ms**, comandos perdidos
  **0**; reinício do shell **≤ 1 s**; auto-medição a cada **15 min**; nenhuma linha de log repetida **> 10/min**; em
  8 h o PSS do shell cresce **< 10 %** após a 1ª hora; PSS total (shell + applets) **< 250 MB**; parado, **0 %** de CPU.
- **Thread de UI sem I/O:** nada de `std::fs`, `Config::new`, `Command::…spawn()`, `Connection::session()/system()`
  nem `block_on` dentro de `update()/view()/subscription()` de código que roda no shell ou nos applets.
- **Processos lançados pelo shell** (apps e auxiliares) saem **sempre** por `shared::spawn` (Task 13): escopo
  systemd próprio e ambiente da sessão. Nunca herdam a fatia, o `MemorySwapMax=0` nem o peso de CPU do shell.
- **`std::process::exit` proibido** em código hospedado no shell (um serviço que perde o nome D-Bus devolve `Err` e
  o supervisor tenta de novo). Só `shell::wl_health` (Task 44) e o gancho de pânico (Task 4) encerram o processo.
- **Eventos globais do iced** (teclado, `Unfocused`, `Opened`) chegam a todas as partes: cada parte só reage ao que
  `Part::owns(id)` confirma como seu.
- **Módulos novos:** a **última task sequencial antes** de uma onda paralela cria os arquivos-esqueleto (vazios)
  e as linhas `mod` dos módulos que aquela onda vai preencher (está dito em cada uma); trabalhador de onda paralela
  não edita `mod.rs`. Tasks da mesma onda não dependem uma da outra para compilar. Arquivo novo: 200–400 linhas,
  teto 800.
- **Tokens de design:** todos nascem na Task 29; as tasks de conversão (35–39) só os usam. Faltou um → o
  trabalhador relata, e o controlador o acrescenta entre ondas (ninguém edita `design/tokens.rs` em paralelo).
- **Textos de UI** só por `shared::locale` (pt/en, e fr onde já existe). Código e comentários em inglês, como o repo.
- **Licença de corrigir o plano:** se o código deste plano não compilar, contradisser as assinaturas reais ou falhar
  nos testes da própria task, corrija para satisfazer o teste e relate a divergência; nunca altere o teste para
  acomodar implementação defeituosa. TDD: RED → GREEN → REFACTOR.

## Foco de revisão

1. **Atualização com applets antigos vivos** (o `install.sh` troca o binário; o shell reinicia novo, os applets
   seguem com o código velho até o painel reiniciar): variante desconhecida é ignorada com log; versão incompatível
   → o shell responde `Incompatible` e o applet sai para o `cosmic-panel` relançá-lo → Tasks 2 e 8.
2. **Shell reinicia no meio de uma interação** (menu aberto, hover ativo): o applet reconecta, reenvia `Hello`,
   hover e geometria; discretos pendentes chegam uma vez, na ordem; nenhum toggle duplicado → Tasks 3 e 8.
3. **App lançado pelo shell** herdaria fatia de alta prioridade, `MemorySwapMax=0` e o ambiente enxuto da unidade
   systemd (sem o `PATH` do login): todo lançamento passa por escopo próprio + ambiente da sessão → Task 13.
4. **Serviço de fundo em laço de queda ou nome D-Bus tomado por outro** (ex.: outro daemon de notificações): recuo
   exponencial, UI respondendo, processo vivo → Tasks 4 e 20.
5. **Monitor piscando, três monitores iguais, EDID genérico (HDMI-A-1), janela que mudou de saída 300 ms antes do
   sumiço**: nada de devolução para o monitor errado, nada de briga com o guardião → Task 26.

---

## Mapa de arquivos

| Arquivo | Responsabilidade | Task |
|---|---|---|
| `Cargo.toml`, `Cargo.lock`, `src/shared/pins.rs` | Pins da época 1.12 declarados e conferidos | 0 |
| `src/shell/mod.rs`, `src/shell/app.rs` | Entrada do modo `shell`; `Shell` (roteia partes e clientes) | 1, 8, 14, 16, 20, 25, 28, 33, 47, 48 |
| `src/shared/sd_notify.rs` | READY/WATCHDOG (uma cópia) | 1 |
| `src/shell/proto.rs` | Quadros, versão, comandos e eventos do socket | 2 |
| `src/shell/queue.rs` | Fila do cliente: último vence × discretos | 3 |
| `src/shell/supervisor.rs` | `catch_unwind`, reinício com recuo, gancho de pânico | 4 |
| `src/shell/activation.rs` | `LISTEN_FDS`, caminho do socket | 5 |
| `data/shell/*` | `.service`, `.socket`, `.slice` do shell | 6 |
| `scripts/carga.sh`, `scripts/prioridade.sh`, `scripts/medir-antes.sh`, `tests/carga.sh` | Carga artificial, prova de prioridade, medição "antes" | 7 |
| `src/shell/server.rs`, `src/shell/client.rs` | Lado shell e lado applet da conexão | 8 |
| `src/shell/ctl.rs` | Cliente mínimo (atalhos, depuração) | 9, 16, 25, 47, 48 |
| `src/shell/surfaces.rs` | Máquina de estados de superfícies transitórias | 10 |
| `src/shell/capture.rs`, `src/shared/capture/worker.rs` | Agendador de capturas, `ThumbStore`, portão por janela | 11 |
| `src/shell/part.rs` | Hospedagem de partes (`Part`, `lift`, `owns_any`) | 12, 28 |
| `src/shared/spawn.rs` | Lançador único (escopo, ambiente, reaper) | 13 |
| `src/bar/popups/host.rs`, `src/bar/shell_link.rs`, `src/bar/app.rs` | Popups como parte; applet fala com o shell | 14, 15, 34, 35 |
| `src/start/*`, `src/shell/dbus.rs` | Menu como parte; D-Bus compartilhado | 16, 36 |
| `src/central/clipboard/service.rs`, `src/central/notifications/service.rs`, `src/central/panels/*` | Serviços supervisionáveis; painéis como parte | 17–20 |
| `src/shell/services.rs`, `src/shell/feed/{sensors,central,taskbar}.rs` | Registro de serviços; estado pronto para applets | 20–22, 33 |
| `src/switcher/*`, `src/logi/mod.rs` | Switcher como parte; logi supervisionável | 23–25, 37 |
| `src/shell/outputs.rs`, `src/shell/windows.rs`, `src/shell/guardian.rs`, `src/shell/state.rs` | Identidade de saída, mapa janela→saída, lista única de janelas, guardião | 26–28 |
| `src/shared/design/*`, `src/shared/guards/*`, `src/shared/texts.rs` | Tokens, componentes, guardas de código (catraca de literais, UI sem I/O), textos comuns | 16, 20, 29, 30, 34–39, 46 |
| `src/shell/apps.rs`, `src/shell/icons.rs`, `src/shell/pinned.rs` | Índice de `.desktop`, ícones pré-rasterizados, fixados | 31, 32 |
| `src/shared/cache_cap.rs`, `src/shell/janitor.rs`, `src/shared/debounce.rs`, `src/shared/ratelimit.rs`, `src/shell/wl_health.rs` | Tetos, escrita agrupada, limite de log, saúde do Wayland | 41–44 |
| `src/shell/selfmeasure.rs`, `src/shell/latency.rs`, `scripts/medir-latencia.sh` | Auto-medição, latências, metas | 47, 48 |
| `install.sh`, `setup.sh`, `config/cosmic/…/custom`, `data/**` | Instalação, unidades, atalhos | 9, 20, 25, 49 |

## Ondas

| Onda | Tasks | Entrega (a barra funciona ao fim de cada uma) |
|---|---|---|
| 0 | 0 | libcosmic 1.12, suíte verde |
| 1A · 1B · 1C · 1D | 1 · 2, 4–7 · 3, 9 · 8 | Shell vazio rodando ao lado do que existe; socket, protocolo, prioridade |
| 2A · 2B · 2C | 10–13 · 14–15 · 16 | Prévia, menu de contexto e menu Iniciar no shell |
| 3A · 3B · 3C | 17–19 · 20 · 21–22 | Central no shell; Canto e Monitor finos |
| 4A · 4B | 23–24 · 25 | Alt+Tab e Logitech no shell |
| 5A · 5B · 5C | 26 · 27 · 28 | Lista única de janelas; devolução ao monitor |
| 6A · 6B · 6C · 6D | 29–32 · 33 · 34–39 · 40 | Um design, um carregamento, applet da barra fino, sem redesenho à toa |
| 7A · 7B | 41–45 · 46 | Tetos, escrita agrupada, logs, UI sem I/O |
| 8 | 47 | Auto-medição e latências |
| 9 | 48 | Carga com as metas |
| 10 | 49–51 | Instalação final, atalhos, limpeza |
| — | 52 | Verificação final (Diretor) |

> **Para executar, vale o "Cronograma paralelo" (fim do plano):** 5 fases com até 6 frentes em worktrees próprios.
> A tabela acima fica como a ordem lógica das entregas.

Tasks da mesma onda têm arquivos disjuntos, compilam uma sem a outra e podem rodar em paralelo no mesmo
diretório. **Fases de risco:** 0, 8, 14, 15, 16, 20, 22,
27, 28, 33, 34, 36.

---

## Onda 0 — época 1.12

### Task 0: libcosmic 5a8bd94 → be7937d, pins declarados — FASE DE RISCO

**Onda:** 0 · **Depende de:** — · **Trabalhador:** sonnet high

**Files:**
- Modify: `Cargo.toml`, `Cargo.lock`, o que deixar de compilar em `src/` (só o necessário)
- Create: `src/shared/pins.rs` · Modify: `src/shared/mod.rs` (`#[cfg(test)] mod pins;`)

**Interfaces:**
- Produz: `[package.metadata.pins]` no `Cargo.toml` — a tabela abaixo, literal (fonte: `Cargo.lock` do
  `cosmic-applets` `epoch-1.12.0` = `c0fca14`, lido com `gh api`; é o pacote instalado, `cosmic-applets 1:1.12.0-1.1`):

```toml
[package.metadata.pins]
"https://github.com/pop-os/libcosmic" = "be7937d5c2495d002311709d0e68c3f8f845265a"
"https://github.com/pop-os/cosmic-panel" = "45340f50c8d59135646340f77566390832e8197e"
"https://github.com/pop-os/cosmic-settings" = "ee6ea8a325dc9fdd0df7e7e0a4313e270d82bd1c"
"https://github.com/pop-os/cosmic-settings-daemon" = "212f39a25fde26b53edde98446ec8de5e52c8e31"
"https://github.com/pop-os/dbus-settings-bindings" = "6ccc9fbf034220f0142bc907a7d7513b49aba0e1"
"https://github.com/pop-os/cosmic-protocols" = "c0cff4db14c37ed954983158e4055aa94c7741d9"
```

- [ ] **Passo 1: teste que falha** (`src/shared/pins.rs`)

```rust
const LOCK: &str = include_str!("../../Cargo.lock");
const MANIFEST: &str = include_str!("../../Cargo.toml");

/// (source url, sha) pairs of `[package.metadata.pins]`.
fn declared_pins(manifest: &str) -> Vec<(String, String)>;
/// Distinct commit shas (after `#`) of lock lines `source = "git+<url>…"`; `<url>` matches with or
/// without a trailing `//` or `.git`, and whatever `?rev=`/`?tag=` follows.
fn lock_revs(lock: &str, url: &str) -> Vec<String>;

#[test]
fn the_manifest_declares_the_six_cosmic_sources() {
    assert_eq!(declared_pins(MANIFEST).len(), 6);
}
#[test]
fn the_lock_has_exactly_the_revision_the_manifest_declares_for_each_source() {
    for (url, sha) in declared_pins(MANIFEST) {
        assert_eq!(lock_revs(LOCK, &url), vec![sha], "{url}");
    }
}
```

- [ ] **Passo 2:** `TESTE shared::pins` → FALHA (`libcosmic` em `5a8bd94…`, `dbus-settings-bindings` em duas revisões).
- [ ] **Passo 3: mover os pins.** Para cada fonte, `cargo update -p <pacote> --precise <sha>` em todos os pacotes
  dela (nomes: `grep -B2 '<url>' Cargo.lock`). No `Cargo.toml`: os dois crates de acessibilidade passam de
  `rev = "ae5c750"` para `rev = "ee6ea8a"`; o comentário "Same pins as cosmic-applets epoch-1.10.0" vira
  "epoch-1.12.0". **Não** pôr `rev` na dependência `libcosmic` (duas fontes = duas cópias; `gaps.md`).
- [ ] **Passo 4:** `BUILD` e corrigir cada erro de compilação do salto de 45 commits da libcosmic, sem mudar
  comportamento (o precedente é a nota de `central/corner.rs:41`, "libcosmic 5a8bd94: surface actions carry the
  message type too").
- [ ] **Passo 5:** `SUITE` → 1121 passed, 0 failed, 5 ignored. Atualizar em `gaps.md` a entrada "libcosmic sem `rev`".

---

## Onda 1 — esqueleto, socket, protocolo, prioridade

### Task 1: modo `shell`, `panic = "unwind"`, sd_notify único

**Onda:** 1A · **Depende de:** 0 · **Trabalhador:** sonnet high

**Files:**
- Modify: `Cargo.toml` (`panic = "unwind"`), `src/main.rs`, `src/shared/mod.rs`, `src/central/panels/watchdog.rs`,
  `src/switcher/service.rs`
- Create: `src/shell/mod.rs`, `src/shell/app.rs`, `src/shared/sd_notify.rs`; esqueletos vazios
  `src/shell/{proto,queue,supervisor,activation,server,client,ctl}.rs` com as linhas `mod` em `src/shell/mod.rs`

**Interfaces:**
- Produz:

```rust
// src/main.rs: enum Mode ganha `Shell`; mode(_, Some("shell")) => Some(Mode::Shell) => exit_code(shell::run())
// src/shell/mod.rs
pub const APP_ID: &str = "io.github.Aenes0.CosmicTaskbar.Shell";
/// "wgpu" unless COSMIC_TASKBAR_SHELL_BACKEND is exactly "tiny-skia".
pub fn backend(env: Option<&str>) -> &'static str;
/// Sets ICED_BACKEND = backend(..), TOKIO_WORKER_THREADS=4 if unset, the log
/// ("warn,cosmic_taskbar=info,usvg=error"), journal identifier "cosmic-taskbar-shell", then runs `Shell`
/// with Settings no_main_window(true).exit_on_close(false).transparent(true).
pub fn run() -> cosmic::iced::Result;
// src/shell/app.rs
pub struct Shell { core: cosmic::app::Core }
#[derive(Debug, Clone)] pub enum Msg { Ready, Beat }
// src/shared/sd_notify.rs (o corpo de central/panels/watchdog.rs, movido)
pub fn ready(); pub fn beat(); pub fn period() -> Option<std::time::Duration>;
pub fn period_of(usec: Option<&str>, pid: Option<&str>, own: u32) -> Option<std::time::Duration>;
```

- `central/panels/watchdog.rs` e as funções `sd_ready/sd_beat/watchdog_period` de `switcher/service.rs` passam a
  chamar `shared::sd_notify` (os testes existentes ficam e continuam passando).
- `Shell`: `Msg::Ready` → `sd_notify::ready()` (emitida uma vez pela `init`); `Msg::Beat` de
  `iced::time::every(period)` só quando `sd_notify::period()` é `Some`.

- [ ] **Passo 1: testes que falham**

```rust
// src/main.rs
#[test] fn shell_is_a_part() { assert_eq!(mode("cosmic-taskbar", Some("shell")), Some(Mode::Shell)); }
// src/shell/mod.rs
#[test] fn the_shell_draws_on_the_gpu_unless_told_otherwise() {
    assert_eq!(backend(None), "wgpu");
    assert_eq!(backend(Some("tiny-skia")), "tiny-skia");
    assert_eq!(backend(Some("nonsense")), "wgpu");
}
// src/shared/sd_notify.rs
#[test] fn the_beat_is_half_the_watchdog_and_only_for_the_watched_pid() {
    assert_eq!(period_of(Some("20000000"), None, 7), Some(Duration::from_secs(10)));
    assert_eq!(period_of(Some("20000000"), Some("7"), 7), Some(Duration::from_secs(10)));
    assert_eq!(period_of(Some("20000000"), Some("8"), 7), None);
    assert_eq!(period_of(None, None, 7), None);
}
```

- [ ] **Passo 2:** `TESTE shell` → FALHA (não compila). **Passo 3:** implementar as assinaturas acima.
- [ ] **Passo 4:** `SUITE` → 1124 passed, 0 failed. `BUILD` verde.

### Task 2: protocolo do socket (`src/shell/proto.rs`)

**Onda:** 1B · **Depende de:** 1 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/proto.rs` (esqueleto → conteúdo)

**Interfaces:**
- Consome: `crate::bar::popups::proto::{AnchorEdge, MenuAction}` (já `Serialize`).
- Produz (tipos de fio: `Debug + Clone + PartialEq + Serialize + Deserialize`; `ProtoError`: `Debug + PartialEq`):

```rust
pub const PROTO_VERSION: u16 = 1;
pub const MAX_FRAME: usize = 1 << 20;
/// Wire: u32 little-endian length, then that many bytes of serde_json.
pub struct Frame<T> { pub seq: u64, pub sent_us: u64, pub body: T }   // sent_us: CLOCK_MONOTONIC, µs
pub enum ProtoError { TooLarge(usize), Json(String) }
pub fn encode<T: Serialize>(frame: &Frame<T>) -> Result<Vec<u8>, ProtoError>;
#[derive(Default)] pub struct Decoder { /* bytes not yet a whole frame */ }
impl Decoder {
    pub fn push(&mut self, bytes: &[u8]);
    /// Next whole frame. A frame whose JSON is valid but names an unknown variant yields
    /// `Ok(Some(Err(seq)))`: skipped by the caller with one log line, never fatal.
    pub fn next<T: DeserializeOwned>(&mut self) -> Result<Option<Result<Frame<T>, u64>>, ProtoError>;
}
pub enum Client { Taskbar, Start, Corner, Monitor, Ctl }
pub struct Hello { pub version: u16, pub client: Client, pub output: String, pub pid: u32,
                   pub env: Vec<(String, String)> }
pub enum Topic { Bar, Central, Sensors }
pub struct Hover { pub anchor: AnchorEdge, pub icon_center: f32, pub app_id: String, pub icon_name: String,
                   pub window_ids: Vec<String> }
pub struct MenuRequest { pub anchor: AnchorEdge, pub icon_center: f32, pub app_id: String,
    pub original_app_id: String, pub app_name: String, pub icon_name: String, pub exec: Option<String>,
    pub terminal: bool, pub is_pinned: bool, pub actions: Vec<MenuAction>, pub window_ids: Vec<String> }
pub struct Geometry { pub icon_px: u16, pub scale: f32 }
pub enum StartAction { Toggle, Tools, Close }
pub enum PanelWhich { Central, Monitor }
pub enum PanelAction { Toggle, Open(String), Close }
pub enum SwitcherAction { Show { reverse: bool, output: String }, Overview { output: String }, Cycle(i32), Release, Hide }
pub enum WindowAction { Activate(String), Toggle(String), Minimize(String), Close(String), CloseMany(Vec<String>) }
pub struct LaunchRequest { pub app_id: String, pub action: Option<String>, pub gpu: Option<usize> }
pub enum PinAction { PinBar(String), UnpinBar(String), ReorderBar(Vec<String>) }
pub enum TrayAction { Activate(usize), Secondary(usize), Scroll(usize, i32) }
pub enum AppletCmd {
    Hello(Hello), Ping, Subscribe(Vec<Topic>),
    Geometry(Geometry), Hover(Option<Hover>),                         // o mais recente vence
    Preview(Hover), Menu(MenuRequest), Dismiss,                        // discretos (Onda 2)
    Start(StartAction), Panel { which: PanelWhich, action: PanelAction }, Switcher(SwitcherAction),
    Window(WindowAction), Launch(LaunchRequest), Pin(PinAction), ShowDesktop, Tray(TrayAction),
}
pub enum ShellEvent {
    Welcome { version: u16, shell_pid: u32 }, Incompatible { shell_version: u16 }, Pong,
    Feed { topic: Topic, rev: u64, body: serde_json::Value },
}
```

- [ ] **Passo 1: testes que falham**

```rust
#[test] fn a_frame_survives_the_wire() {
    let f = Frame { seq: 7, sent_us: 1, body: AppletCmd::Start(StartAction::Tools) };
    let mut d = Decoder::default();
    d.push(&encode(&f).unwrap());
    assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(f)));
    assert_eq!(d.next::<AppletCmd>().unwrap(), None);
}
#[test] fn frames_split_at_any_byte_still_come_out_whole_and_in_order() {
    let a = encode(&Frame { seq: 1, sent_us: 0, body: AppletCmd::Ping }).unwrap();
    let b = encode(&Frame { seq: 2, sent_us: 0, body: AppletCmd::Dismiss }).unwrap();
    let all = [a, b].concat();
    for cut in 0..all.len() {
        let mut d = Decoder::default();
        d.push(&all[..cut]); d.push(&all[cut..]);
        let seqs: Vec<u64> = std::iter::from_fn(|| d.next::<AppletCmd>().unwrap()).map(|f| f.unwrap().seq).collect();
        assert_eq!(seqs, vec![1, 2], "cut at {cut}");
    }
}
#[test] fn a_frame_over_the_limit_is_refused_before_it_is_buffered() {
    let mut d = Decoder::default();
    d.push(&((MAX_FRAME as u32 + 1).to_le_bytes()));
    assert_eq!(d.next::<AppletCmd>(), Err(ProtoError::TooLarge(MAX_FRAME + 1)));
}
#[test] fn a_command_this_version_does_not_know_is_skipped_not_fatal() {     // Foco de revisão 1
    let raw = br#"{"seq":9,"sent_us":0,"body":{"FromTheFuture":{"x":1}}}"#;
    let mut wire = (raw.len() as u32).to_le_bytes().to_vec(); wire.extend_from_slice(raw);
    wire.extend(encode(&Frame { seq: 10, sent_us: 0, body: AppletCmd::Ping }).unwrap());
    let mut d = Decoder::default(); d.push(&wire);
    assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Err(9)));
    assert_eq!(d.next::<AppletCmd>().unwrap().unwrap().unwrap().seq, 10);
}
#[test] fn garbage_that_is_not_json_is_an_error() {
    let mut d = Decoder::default(); d.push(&3u32.to_le_bytes()); d.push(b"\xff\xff\xff");
    assert!(matches!(d.next::<AppletCmd>(), Err(ProtoError::Json(_))));
}
```

- [ ] **Passo 2:** `TESTE shell::proto` → FALHA. **Passo 3:** implementar. **Passo 4:** `TESTE shell::proto` → 5 passed; `SUITE` +5.

### Task 3: fila do cliente (`src/shell/queue.rs`)

**Onda:** 1C · **Depende de:** 2 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/queue.rs`

**Interfaces:**
- Consome: `proto::{AppletCmd, Frame, Hello}`.
- Produz:

```rust
pub enum Slot { Hover, Geometry, Subscribe }
pub enum Class { Latest(Slot), Discrete }
/// Hover/Geometry/Subscribe are Latest; Hello and everything else are Discrete.
pub fn class(cmd: &AppletCmd) -> Class;
pub const DISCRETE_CAP: usize = 64;
pub enum Pushed { Queued, Replaced, Overflow(AppletCmd) }   // Overflow: the oldest discrete, handed back to be logged
pub struct Outbox { /* one FIFO; a Latest command replaces, in place, an unsent one of its slot */ }
impl Outbox {
    pub fn new(hello: Hello) -> Self;                       // Hello is the first frame
    pub fn push(&mut self, cmd: AppletCmd) -> Pushed;
    pub fn next(&mut self, now_us: u64) -> Option<Frame<AppletCmd>>;   // seq 1, 2, 3… for the life of the Outbox
    /// The connection dropped: Hello and the last value of each Latest slot go to the front again,
    /// then the discretes that were never handed out by `next`, in their order.
    pub fn on_reconnect(&mut self);
    pub fn len(&self) -> usize;
}
```

- [ ] **Passo 1: testes que falham**

```rust
#[test] fn hello_goes_first_then_commands_in_the_order_pushed() { /* seqs 1,2,3; bodies Hello, Menu, Dismiss */ }
#[test] fn a_newer_hover_replaces_an_unsent_one_and_keeps_its_place() {
    // push Hover(A), Menu, Hover(B) → next() gives Hello, Hover(B), Menu; push returned Queued, Queued, Replaced
}
#[test] fn a_hover_already_sent_is_not_replaced_a_new_one_queues_after() { /* next(); push Hover(B) → Queued */ }
#[test] fn discretes_are_never_replaced_or_reordered() { /* Menu, Dismiss, Menu → same three, same order */ }
#[test] fn past_the_cap_the_oldest_discrete_is_handed_back_not_lost_in_silence() {
    // DISCRETE_CAP + 1 pushes of Dismiss → the last push returns Pushed::Overflow(_); len() == DISCRETE_CAP + 1 (Hello)
}
#[test] fn reconnecting_resends_hello_hover_and_geometry_but_no_discrete_already_sent() {   // Foco de revisão 2
    // push Geometry, Hover(A), Menu; drain with next(); push Dismiss; on_reconnect()
    // → next() bodies: Hello, Geometry, Hover(A), Dismiss  (Menu is not sent twice); seqs keep growing
}
#[test] fn a_hover_cleared_before_reconnect_is_resent_as_cleared() { /* Hover(Some), Hover(None) → resends Hover(None) */ }
```

- [ ] **Passo 2:** `TESTE shell::queue` → FALHA. **Passo 3:** implementar. **Passo 4:** → 7 passed; `SUITE` +7.

### Task 4: supervisor e gancho de pânico (`src/shell/supervisor.rs`)

**Onda:** 1B · **Depende de:** 1 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/supervisor.rs`

**Interfaces:**
- Produz:

```rust
pub struct Policy { pub min: Duration, pub max: Duration, pub reset_after: Duration }
impl Default for Policy { /* min 250 ms, max 30 s, reset_after 60 s */ }
/// min * 2^(failures-1), capped at max; 0 failures → Duration::ZERO.
pub fn backoff(policy: &Policy, consecutive_failures: u32) -> Duration;
#[derive(Debug, PartialEq)] pub enum Exit { Finished, Failed(String), Panicked(String) }
pub fn run_once(service: impl FnOnce() -> Result<(), String> + std::panic::UnwindSafe) -> Exit;
#[derive(Clone, Default)] pub struct Stop(/* Arc<AtomicBool> */);
impl Stop { pub fn requested(&self) -> bool; pub async fn wait(&self); }   // wait: polls every 250 ms
pub struct Handle;
impl Handle { pub fn stop(&self); pub fn restarts(&self) -> u32; pub fn name(&self) -> &'static str; }
/// A named thread that runs `service` again, after `backoff`, every time it returns or panics, until
/// stopped; a run longer than `reset_after` zeroes the failure count. Each restart logs name and reason.
pub fn spawn(name: &'static str, policy: Policy,
             service: impl Fn(Stop) -> Result<(), String> + Send + Sync + 'static) -> Handle;
/// Whether a panic must end the process: yes, unless the panicking thread is a supervised one.
pub fn must_abort(supervised: bool) -> bool;
/// Default hook (prints where), then `std::process::abort()` when `must_abort`. Called first in `main`
/// for every mode: outside the shell no thread is supervised, so a panic still ends the process as today.
pub fn install_panic_hook();
```

- [ ] **Passo 1: testes que falham**

```rust
#[test] fn the_wait_doubles_up_to_the_cap() {
    let p = Policy::default();
    assert_eq!(backoff(&p, 0), Duration::ZERO);
    assert_eq!(backoff(&p, 1), Duration::from_millis(250));
    assert_eq!(backoff(&p, 3), Duration::from_secs(1));
    assert_eq!(backoff(&p, 40), Duration::from_secs(30));
}
#[test] fn a_panic_is_caught_and_named() {
    assert_eq!(run_once(|| Ok(())), Exit::Finished);
    assert_eq!(run_once(|| Err("no bus".into())), Exit::Failed("no bus".into()));
    assert!(matches!(run_once(|| panic!("boom")), Exit::Panicked(why) if why.contains("boom")));
}
#[test] fn a_service_that_keeps_falling_is_restarted_with_growing_waits_not_in_a_spin() {   // Foco de revisão 4
    // policy min 10 ms, max 40 ms; service counts runs and panics; after 200 ms: 3 <= runs <= 8, restarts() == runs - 1
}
#[test] fn stopping_ends_it_and_it_is_not_started_again() { /* service loops until stop.requested(); stop(); runs == 1 */ }
#[test] fn only_an_unsupervised_panic_ends_the_process() { assert!(must_abort(false)); assert!(!must_abort(true)); }
```

- [ ] **Passo 2:** `TESTE shell::supervisor` → FALHA. **Passo 3:** implementar (a marca "supervisionada" é um
  `thread_local!` ligado por `spawn`). **Passo 4:** → 5 passed; `SUITE` +5.

### Task 5: socket activation (`src/shell/activation.rs`)

**Onda:** 1B · **Depende de:** 1 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/activation.rs`

**Interfaces:**
- Produz:

```rust
/// `$XDG_RUNTIME_DIR/cosmic-taskbar/shell.sock` (`std::env::temp_dir()` when the variable is unset).
pub fn socket_path() -> std::path::PathBuf;
/// The descriptors systemd handed over: 3..3+LISTEN_FDS when LISTEN_PID is this process; else none.
pub fn listen_fds(listen_pid: Option<&str>, listen_fds: Option<&str>, own_pid: u32) -> Vec<std::os::fd::RawFd>;
/// The activated socket (fd 3) or, run by hand, one bound at `socket_path()`: a file already there is
/// removed only if connecting to it is refused (never the socket of a live shell). Mode 0600, dir 0700.
pub fn listener() -> std::io::Result<std::os::unix::net::UnixListener>;
```

- [ ] **Passo 1: testes que falham**

```rust
#[test] fn fds_are_taken_only_when_meant_for_this_process() {
    assert_eq!(listen_fds(Some("42"), Some("1"), 42), vec![3]);
    assert_eq!(listen_fds(Some("42"), Some("2"), 42), vec![3, 4]);
    assert!(listen_fds(Some("41"), Some("1"), 42).is_empty());
    assert!(listen_fds(None, Some("1"), 42).is_empty());
    assert!(listen_fds(Some("42"), Some("x"), 42).is_empty());
}
#[test] fn a_stale_socket_file_is_replaced_and_a_live_one_is_not() {
    // temp dir as XDG_RUNTIME_DIR via a helper `listener_at(path)`: bind; drop the listener keeping the file;
    // listener_at(path) is Ok. With a listener still alive at path: listener_at(path) is Err(AddrInUse).
}
```

- [ ] **Passo 2:** `TESTE shell::activation` → FALHA. **Passo 3:** implementar (`listener()` chama
  `listener_at(&socket_path())` quando `listen_fds(..)` vem vazio). **Passo 4:** → 2 passed; `SUITE` +2.

### Task 6: unidades do shell (`data/shell/`)

**Onda:** 1B · **Depende de:** — · **Trabalhador:** haiku high (os arquivos vêm inteiros abaixo)

**Files:**
- Create: `data/shell/cosmic-taskbar-shell.socket.in`, `data/shell/cosmic-taskbar-shell.service.in`,
  `data/shell/cosmic-taskbar.slice`, `tests/shell_units.sh`

```ini
# data/shell/cosmic-taskbar-shell.socket.in
[Unit]
Description=cosmic-taskbar: socket do shell (applets e atalhos)

[Socket]
ListenStream=%t/cosmic-taskbar/shell.sock
SocketMode=0600
DirectoryMode=0700
Backlog=128

[Install]
WantedBy=sockets.target
```

```ini
# data/shell/cosmic-taskbar-shell.service.in
[Unit]
Description=cosmic-taskbar: shell (prévia, menus, Iniciar, Central, Alt+Tab, avisos)
Requires=cosmic-taskbar-shell.socket
After=cosmic-taskbar-shell.socket graphical-session.target
PartOf=graphical-session.target
StartLimitIntervalSec=0

[Service]
Type=notify
NotifyAccess=main
ExecStart=@bindir@/cosmic-taskbar shell
WatchdogSec=20
Restart=always
RestartSec=100ms
RestartSteps=5
RestartMaxDelaySec=5s
Slice=cosmic-taskbar.slice
# 100 is the floor a user unit may ask for.
OOMScoreAdjust=100
MemoryMin=96M
MemoryLow=256M
MemoryMax=1G
MemorySwapMax=0
TasksMax=256
NoNewPrivileges=yes

[Install]
WantedBy=graphical-session.target
```

```ini
# data/shell/cosmic-taskbar.slice
[Unit]
Description=cosmic-taskbar: fatia do shell, à frente de builds e agentes

[Slice]
CPUWeight=10000
IOWeight=5000
MemoryMin=96M
MemoryLow=256M
```

- [ ] **Passo 1:** escrever `tests/shell_units.sh`: copia os três arquivos para um diretório temporário trocando
  `@bindir@` por `/usr/bin`, roda `systemd-analyze --user verify` em cada um (falha se houver saída de erro) e
  confere com `grep -q` as chaves `Restart=always`, `MemorySwapMax=0`, `Slice=cosmic-taskbar.slice`,
  `Type=notify`, `ListenStream=%t/cosmic-taskbar/shell.sock`. Sai ≠ 0 na primeira falta.
- [ ] **Passo 2:** `flatpak-spawn --host sh <WT>/tests/shell_units.sh` → FALHA (arquivos ausentes).
- [ ] **Passo 3:** criar os três arquivos, literais. **Passo 4:** o script → `ok` e código 0.

### Task 7: carga artificial, prova de prioridade e medição "antes"

**Onda:** 1B · **Depende de:** — · **Trabalhador:** sonnet high

**Files:** Create: `scripts/carga.sh`, `scripts/prioridade.sh`, `scripts/medir-antes.sh`, `tests/carga.sh`

**Interfaces:**
- Consome (Task 9): `cosmic-taskbar ctl ping` imprime uma linha `pong <µs>` e sai 0.
- Produz:
  - `scripts/carga.sh start [--segundos N] | stop | status`: dentro do sandbox reexecuta no host (como
    `scripts/measure.sh`). **Recusa-se a rodar com jogo aberto** (função `jogo_aberto`: `pgrep -fa
    'GTA|proton|wine'` sem as linhas com `painel.py` ou `portwatch`). `start` (padrão 120 s, teto 600 s) cria, em
    `systemd-run --user --scope --slice=carga.slice --unit=carga-cpu`, um laço ocupado por núcleo (`nproc`), metade
    com `nice -n -8` (o nice do Claude Code; se `nice` recusar, nice 0 e avisa); e, em `--unit=carga-mem` com
    `-p MemoryMax=<alvo+512M> -p OOMScoreAdjust=1000`, um `python3` que aloca e toca 85 % de `MemAvailable` (teto
    16 GiB). `stop` para as duas unidades. Nada é instalado.
  - `scripts/prioridade.sh`: com a carga ligada, 200× `cosmic-taskbar ctl ping`; imprime `p50_us`, `p95_us`,
    `max_us`, e do shell `Nice`, cgroup, `VmSwap` (de `/proc/<pid>/status`) e `majflt`. Sai ≠ 0 se `p95_us > 20000`
    ou `VmSwap ≠ 0`.
  - `scripts/medir-antes.sh`: na versão **instalada hoje**, sob a mesma carga, 50× cada: tempo de
    `cosmic-taskbar --menu` voltar (duas chamadas: abre e fecha), tempo de conectar e escrever a linha `"HideAll"` em
    `$XDG_RUNTIME_DIR/cosmic-taskbar-popups.sock`; imprime p50/p95 e o `VmSwap` de cada processo `cosmic-taskbar`.

- [ ] **Passo 1:** `tests/carga.sh`: com um `pgrep` falso no `PATH`, (a) saída `123 /x/GTA5.exe` → `carga.sh start`
  sai ≠ 0 sem criar unidade; (b) saída só com `painel.py` → `jogo_aberto` devolve "fechado"; (c) `sh -n` nos três
  scripts; (d) `carga.sh start --segundos 9999` é recusado.
- [ ] **Passo 2:** `sh tests/carga.sh` → FALHA. **Passo 3:** escrever os scripts. **Passo 4:** → `ok`.

### Task 8: servidor, cliente e ligação no `Shell` — FASE DE RISCO

**Onda:** 1D · **Depende de:** 2, 3, 4, 5 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/server.rs`, `src/shell/client.rs`, `src/shell/app.rs`, `src/shell/mod.rs`, `src/shared/mod.rs`
· Create (esqueletos vazios da Onda 2A, com as linhas `mod`): `src/shell/{surfaces,capture,part}.rs`, `src/shared/spawn.rs`

**Interfaces:**
- Consome: `proto::*`, `queue::Outbox`, `activation::listener`.
- Produz:

```rust
// src/shell/server.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub struct ConnId(pub u32);
#[derive(Debug, Clone)] pub enum ServerEvent {
    Ready(ServerHandle), Connected { conn: ConnId, hello: Hello },
    Cmd { conn: ConnId, frame: Frame<AppletCmd> }, Gone { conn: ConnId },
}
#[derive(Debug, Clone)] pub struct ServerHandle { /* unbounded sender to the server task */ }
impl ServerHandle {
    pub fn send(&self, conn: ConnId, event: ShellEvent);
    /// To every connection subscribed to `topic`; a connection that has not read the previous one
    /// of that topic only ever gets the newest (coalesced, never queued without bound).
    pub fn publish(&self, topic: Topic, rev: u64, body: serde_json::Value);
    pub fn lost(&self) -> u64;          // commands that never arrived: sum of seq gaps seen
    pub fn subscribers(&self, topic: Topic) -> usize;
}
pub fn handle() -> Option<ServerHandle>;                 // set once the server is up (for services)
pub fn subscription() -> iced::Subscription<ServerEvent>;
/// The accept loop over `listener`, for tests and for `subscription`.
pub async fn serve(listener: tokio::net::UnixListener, events: futures::channel::mpsc::Sender<ServerEvent>);
// src/shell/client.rs
pub const BACKOFF_MS: [u64; 5] = [50, 100, 200, 400, 800];      // then 800
#[derive(Debug, Clone)] pub enum ClientEvent { Ready(ClientHandle), Up, Down, Event(ShellEvent) }
#[derive(Debug, Clone)] pub struct ClientHandle { /* unbounded sender to the connection task */ }
impl ClientHandle { pub fn send(&self, cmd: AppletCmd); }       // never blocks, never drops in silence
pub fn subscription(hello: Hello) -> iced::Subscription<ClientEvent>;
/// The connection task against `path`, for tests and for `subscription`.
pub async fn run(path: PathBuf, hello: Hello, cmds: UnboundedReceiver<AppletCmd>, events: Sender<ClientEvent>);
/// This process's environment for `Hello.env` (all of it; the shell filters).
pub fn own_env() -> Vec<(String, String)>;
```

- Regras: primeiro quadro tem de ser `Hello`; `version != PROTO_VERSION` → `Incompatible` e a conexão fecha; o
  cliente que recebe `Incompatible` registra e **sai do processo com código 0** (o `cosmic-panel` relança o applet
  com o binário novo; `Client::Ctl` só devolve erro). Uma única tarefa escritora por conexão. `Overflow` da fila é
  registrado com `tracing::error!`. `Shell` ganha `Msg::Server(ServerEvent)`: guarda o `ServerHandle`, responde
  `Ping` com `Pong`, e a cada `Connected` chama `shared::spawn::set_session_env` (a partir da Task 13).

- [ ] **Passo 1: testes que falham** (`#[tokio::test]`, socket num diretório temporário)

```rust
async fn frames_arrive_in_the_order_they_were_sent() { /* 1 000 comandos mistos → seqs estritamente crescentes, discretos na ordem */ }
async fn a_client_that_connects_before_anyone_accepts_loses_nothing() {
    // bind the listener (as systemd does), start the client, send 3 commands, only then spawn serve():
    // the server sees Hello + the 3, in order
}
async fn when_the_server_goes_away_the_client_reconnects_and_resends_its_state() {       // Foco de revisão 2
    // send Geometry, Hover(A), Menu; drop the server; start a new one on the same path:
    // it sees Hello, Geometry, Hover(A) and no second Menu; the client emitted Down then Up
}
async fn a_gap_in_seq_is_counted_as_lost() { /* raw frames with seq 1, 2, 5 → handle.lost() == 2 */ }
async fn a_client_of_another_version_is_told_to_leave() {                                 // Foco de revisão 1
    // raw Hello with version 0 → the first event read is Incompatible { shell_version: PROTO_VERSION }, then EOF
}
async fn a_slow_subscriber_only_gets_the_newest_feed() {
    // Subscribe([Sensors]); publish revs 1..=100 without reading; then read all: at most 2 Feed events, the last has rev 100
}
async fn a_ping_is_answered() { /* Ping → Pong */ }
```

- [ ] **Passo 2:** `TESTE shell::server` e `TESTE shell::client` → FALHA. **Passo 3:** implementar.
- [ ] **Passo 4:** → 7 passed; `SUITE` +7; `BUILD` verde.

### Task 9: cliente mínimo `ctl`, gancho de pânico em `main`, instalação do shell

**Onda:** 1C · **Depende de:** 2, 4, 5, 6 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/ctl.rs`, `src/main.rs`, `install.sh`

**Interfaces:**
- Produz:

```rust
// src/shell/ctl.rs — std only: no tokio, no iced, no logging set-up
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(1000);
pub const REPLY_TIMEOUT: Duration = Duration::from_millis(1000);
/// Sends Hello (client Ctl, output from COSMIC_ACTIVE_OUTPUT or "") then `cmd`; with `want_reply`
/// waits for the first event that is not Welcome.
pub fn send_once(path: &Path, cmd: AppletCmd, want_reply: bool) -> io::Result<Option<ShellEvent>>;
/// `cosmic-taskbar ctl <verbo> …`: "ping" prints `pong <µs>`. Unknown verb → usage, code 2. Shell out of
/// reach → "cosmic-taskbar: shell fora do ar (systemctl --user status cosmic-taskbar-shell.socket)", code 1.
pub fn run(args: &[String]) -> std::process::ExitCode;
```

- `src/main.rs`: `Mode::Ctl(usize)` para `ctl`; `main` chama `shell::supervisor::install_panic_hook()` antes de
  tudo e despacha `Mode::Ctl` **antes** de qualquer outra inicialização.
- `install.sh`: depois de instalar o binário, gera `cosmic-taskbar-shell.service` (sed `@bindir@`), copia
  `cosmic-taskbar-shell.socket` e `cosmic-taskbar.slice` para `$units`; no bloco `~/.local`: `enable --now
  cosmic-taskbar-shell.socket`, `enable cosmic-taskbar-shell.service`, `restart cosmic-taskbar-shell.service`.
  As unidades antigas **ficam** (saem com cada peça, Tasks 20 e 25).

- [ ] **Passo 1: testes que falham**

```rust
#[test] fn ctl_is_a_part_and_its_arguments_start_after_it() { assert_eq!(mode("cosmic-taskbar", Some("ctl")), Some(Mode::Ctl(2))); }
#[test] fn a_ping_gets_its_pong() { /* fake std UnixListener answering Welcome, Pong → send_once(.., Ping, true) == Ok(Some(Pong)) */ }
#[test] fn no_shell_is_an_error_within_the_timeout_not_a_hang() {
    // path with no socket → Err within CONNECT_TIMEOUT + 200 ms; a listener that never answers → Err(TimedOut) within REPLY_TIMEOUT + 200 ms
}
#[test] fn an_unknown_verb_is_refused() { assert_eq!(run(&["frobnicate".into()]), ExitCode::from(2)); }
```

- [ ] **Passo 2:** `TESTE shell::ctl` → FALHA. **Passo 3:** implementar. **Passo 4:** → 4 passed; `SUITE` +4;
  `sh -n install.sh`.

**Conferência da Onda 1 (Diretor, jogo fechado, OK do usuário):** (1) `scripts/medir-antes.sh` **antes** de
instalar → guardar a saída no ledger; (2) `./install.sh`; `systemctl --user is-active cosmic-taskbar-shell.service`;
`cosmic-taskbar ctl ping`; (3) `kill -9` no shell → volta em ≤ 1 s e `ctl ping` responde; (4) `scripts/carga.sh
start` + `scripts/prioridade.sh`. Se falhar, tentar nesta ordem, medindo a cada passo, e registrar o `Ruling`:
(a) `Nice=-11` na unidade (o `RLIMIT_NICE` do usuário é 31, que permite até -11); (b) regra do `ananicy-cpp` para
`cosmic-taskbar` (sudo uma vez, só com OK); (c) se o que falhou foi `VmSwap`/falhas de página, drop-in de sistema
com `MemoryLow` em `user@.service` (sudo uma vez, só com OK). (5) `~/.local/share/cgroup-classificador/classificador.py
--simular | grep cosmic-taskbar` → vazio. (6) tempo de `cosmic-taskbar ctl ping` do início do processo ao fim
(`perf stat` ou `time`): se > 20 ms p95 sob carga, `Ruling` para um binário `cosmic-taskbar-ctl` separado.

---

## Onda 2 — prévia, menu de contexto e menu Iniciar no shell

### Task 10: máquina de superfícies transitórias (`src/shell/surfaces.rs`)

**Onda:** 2A · **Depende de:** 8 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/surfaces.rs`

**Interfaces:**
- Produz:

```rust
pub const HOVER_OPEN: Duration = Duration::from_millis(280);
pub const HIDE_GRACE: Duration = Duration::from_millis(240);
pub const SETTLING: Duration = crate::shared::tokens::FOCUS_SETTLING;      // 150 ms
pub const CONFIRM: Duration = Duration::from_millis(400);
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Kind { Preview, Menu, Tools, Start, Panel, Tray }
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub struct Token { pub conn: u32, pub seq: u64 }
#[derive(Debug, Clone, PartialEq)] pub struct Request { pub kind: Kind, pub token: Token, pub output: String, pub key: String }
pub enum Input {
    Intent(Request, Instant),      // the pointer rests on an icon
    Show(Request, Instant),        // open now
    Hide { conn: u32, upto: u64, kind: Option<Kind>, at: Instant },
    Mapped(Instant), Unfocused(Instant), Focused(Instant), Inside(bool, Instant), Tick(Instant),
    OutputGone(String), ConnGone(u32),
}
#[derive(Debug, Clone, PartialEq)] pub enum Effect {
    Prewarm(Request), Open(Request), Retarget(Request), Reveal, Close, DismissOthers, Wake(Instant), Log(&'static str),
}
#[derive(Default)] pub struct Surfaces { /* at most one surface */ }
impl Surfaces {
    pub fn step(&mut self, input: Input) -> Vec<Effect>;
    pub fn shown(&self) -> Option<&Request>;
    pub fn mapped(&self) -> bool;
}
```

- Regras (cada uma tem teste):
  1. `Intent` de prévia com nada aberto → `Prewarm` + `Wake(at + HOVER_OPEN)`; no `Tick` a partir daí → `Reveal`.
     Com uma prévia já revelada na mesma saída → `Retarget` na hora.
  2. Prévia é ignorada enquanto um `Menu`/`Tools`/`Start`/`Panel` está mapeado **ou** foi pedido há menos de
     `CONFIRM`. Pedido sem `Mapped` por `CONFIRM` → `Close` + `Log("surface never confirmed")` e volta a vazio.
  3. `Show` do mesmo `kind`+`key`+`output` com a superfície **mapeada** → `Close` (toggle pela visibilidade real).
     Ainda não mapeada → ignorado (nem segunda superfície, nem fechar).
  4. `Hide` só fecha se `shown.token.conn == conn`, `shown.token.seq <= upto` e `kind` bate (`None` = qualquer).
     Para prévia: com o ponteiro `Inside(true)` é ignorado; senão `Wake(at + HIDE_GRACE)` e fecha no `Tick` se
     nenhum `Intent`/`Show` mais novo chegou.
  5. `Unfocused` antes de `SETTLING` desde `Mapped` → lembrado + `Wake(mapped + SETTLING)`; no `Tick`, se ainda
     sem foco → `Close`; `Focused` no meio cancela. Depois de `SETTLING` → `Close` na hora. Só para kinds com teclado.
  6. `OutputGone(output)` e `ConnGone(conn)` fecham o que estava naquela saída / foi aberto por aquela conexão.
  7. Abrir `Menu`/`Tools`/`Start`/`Panel` emite `DismissOthers`.

- [ ] **Passo 1: testes que falham** (nomes; cada um monta a sequência e compara os `Effect`)

```rust
fn a_late_hide_does_not_close_a_newer_menu()          // Show(Menu, seq 10); Mapped; Hide{conn 1, upto 9} → [] ; shown() is the menu
fn a_hide_from_another_applet_closes_nothing()        // Hide{conn 2, upto u64::MAX} → []
fn an_early_unfocus_closes_once_settled_if_focus_never_came()   // Mapped t0; Unfocused t0+50ms → [Wake(t0+150ms)]; Tick(t0+150ms) → [Close]
fn an_early_unfocus_followed_by_focus_keeps_it_open()
fn a_late_unfocus_closes_at_once()
fn a_menu_that_never_maps_is_dropped_and_previews_work_again()  // Show(Menu) t0; Tick(t0+400ms) → [Close, Log(..)]; Intent(Preview) → [Prewarm, Wake]
fn a_preview_is_ignored_only_while_a_menu_is_up_or_confirming()
fn the_same_menu_asked_again_toggles_only_when_really_visible()
fn a_preview_reveals_280_ms_after_the_pointer_rests()
fn gliding_to_another_app_on_the_same_screen_retargets_the_surface()
fn leaving_hides_after_the_grace_unless_the_pointer_is_on_the_preview()
fn a_new_intent_during_the_grace_cancels_the_hide()
fn a_screen_that_goes_takes_its_surface_and_a_connection_that_drops_takes_its_own()
fn opening_a_menu_dismisses_the_others()
```

- [ ] **Passo 2:** `TESTE shell::surfaces` → FALHA. **Passo 3:** implementar. **Passo 4:** → 14 passed; `SUITE` +14.

### Task 11: agendador de capturas e `ThumbStore`

**Onda:** 2A · **Depende de:** 8 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/capture.rs`, `src/shared/capture/worker.rs`, e os quatro chamadores de
`start_worker` (`src/bar/popups/wayland.rs`, `src/bar/wayland_handler.rs`, `src/start/menu/toplevels.rs`,
`src/switcher/wayland.rs`: só o tipo do portão)

**Interfaces:**
- Muda: em `shared/capture/worker.rs`, o portão passa a receber a janela:
  `worker_loop(rx, gate: impl Fn(&I) -> bool, work, done)` e
  `start_worker(data, max, gate: impl Fn(&I) -> bool + Send + 'static, done)`. Chamadores atuais passam `|_| …`.
- Produz:

```rust
pub const REFRESH: Duration = Duration::from_secs(1);
pub const THUMBS_MAX_BYTES: usize = 64 * 1024 * 1024;
pub struct Scheduler<Id> { /* visible set, in flight, last capture per id, generation */ }
impl<Id: Eq + Hash + Clone> Scheduler<Id> {
    pub fn new() -> Self;
    /// What shows now; returns the ids to capture at once (never one already queued or in flight).
    pub fn show(&mut self, ids: &[Id], now: Instant) -> Vec<Id>;
    pub fn hide(&mut self);                                   // nothing shows: generation += 1
    pub fn generation(&self) -> u64;
    pub fn is_wanted(&self, id: &Id) -> bool;                 // the worker's gate: a job for a window no longer shown costs nothing
    pub fn done(&mut self, id: &Id, generation: u64) -> bool; // false: stale, drop the picture
    pub fn tick(&mut self, now: Instant) -> Vec<Id>;          // shown, not in flight, last capture >= REFRESH ago
}
pub struct ThumbStore { /* id -> Picture, content hash, bytes */ }
impl ThumbStore {
    /// Same size and same pixels as what is there: keeps the handle (no new texture), returns false.
    pub fn put(&mut self, id: &str, w: u32, h: u32, rgba: Vec<u8>) -> bool;
    pub fn get(&self, id: &str) -> Option<&crate::shared::preview_card::Picture>;
    pub fn retain(&mut self, alive: impl Fn(&str) -> bool);
    pub fn bytes(&self) -> usize;                             // never above THUMBS_MAX_BYTES: oldest go first
}
```

- [ ] **Passo 1: testes que falham**

```rust
fn a_window_already_queued_is_not_queued_again()        // show([a,b]) → [a,b]; show([a,b,c]) → [c]
fn nothing_is_captured_again_before_a_second_passes()   // done(a); tick(+500ms) → []; tick(+1s) → [a]
fn a_window_in_flight_is_not_refreshed()
fn hiding_makes_every_pending_answer_stale()            // g = generation(); hide(); done(&a, g) == false; is_wanted(&a) == false
fn hidden_nothing_ticks()                               // hide(); tick(+10s) → []
fn the_same_picture_keeps_its_handle()                  // put(a, 2,2, px) == true; put(a, 2,2, px) == false; handle id unchanged
fn a_changed_picture_or_size_replaces_it()
fn the_store_never_grows_past_its_cap()                 // puts totalling > THUMBS_MAX_BYTES → bytes() <= cap, newest still there
fn a_job_for_a_window_no_longer_wanted_is_answered_none_without_work()   // worker_loop with gate |id| *id != 2 → work ran for 1 and 3 only
```

- [ ] **Passo 2:** `TESTE capture` → FALHA. **Passo 3:** implementar. **Passo 4:** → 9 novos passam; os testes
  existentes de `shared::capture` continuam passando; `SUITE` +9.

### Task 12: hospedagem de partes (`src/shell/part.rs`)

**Onda:** 2A · **Depende de:** 8 · **Trabalhador:** sonnet medium

**Files:** Modify: `src/shell/part.rs`, `src/central/corner.rs` (passa a usar `part::lift`)

**Interfaces:**
- Produz:

```rust
/// A child's task as its host's (what `central/corner.rs::lift` does today, for any pair of types).
pub fn lift<M: Send + 'static, P: Send + 'static>(task: cosmic::app::Task<M>, wrap: fn(M) -> P) -> cosmic::app::Task<P>;
pub fn owns_any(mine: &[Option<iced::window::Id>], id: iced::window::Id) -> bool;
/// An application hosted by the shell.
pub trait Part: cosmic::Application {
    /// Whether `id` is one of this part's surfaces; events for any other id are not its business.
    fn owns(&self, id: iced::window::Id) -> bool;
    /// Takes a fresh copy of the shell's core and applies over it what this part set on its own
    /// (app type, auto blur), so each part looks as it did alone.
    fn adopt_core(&mut self, core: &cosmic::app::Core);
}
```

- [ ] **Passo 1:** testes: `owns_any(&[None, Some(a)], a)`; `!owns_any(&[None, Some(a)], b)`; `!owns_any(&[], a)`.
- [ ] **Passo 2:** `TESTE shell::part` → FALHA. **Passo 3:** implementar; `corner.rs` usa `part::lift` (a função
  local sai). **Passo 4:** → 1 passed (um teste com as três asserções); `SUITE` +1.

### Task 13: lançador único (`src/shared/spawn.rs`)

**Onda:** 2A · **Depende de:** 8 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shared/spawn.rs`

**Interfaces:**
- Produz:

```rust
/// Names never passed on to a launched program.
pub const DROPPED: &[&str] = &["WAYLAND_SOCKET", "X_PRIVILEGED_WAYLAND_SOCKET", "ICED_BACKEND",
    "TOKIO_WORKER_THREADS", "NOTIFY_SOCKET", "WATCHDOG_USEC", "WATCHDOG_PID", "LISTEN_PID", "LISTEN_FDS",
    "LISTEN_FDNAMES", "INVOCATION_ID", "JOURNAL_STREAM", "MANAGERPID", "SYSTEMD_EXEC_PID", "RUST_BACKTRACE",
    "COSMIC_TASKBAR_SHELL_BACKEND"];
/// Also dropped: every name starting with "COSMIC_PANEL_" or "MEMORY_PRESSURE_".
pub fn session_env_filter(env: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)>;
/// The session's environment, as the newest applet or shortcut reported it.
pub fn set_session_env(env: Vec<(String, String)>);
/// What a launched program gets: the session's environment (this process's, filtered, while none was
/// reported) with `extra` over it.
pub fn launch_env(extra: &[(String, String)]) -> Vec<(String, String)>;
/// An app: `cosmic::desktop::spawn_desktop_exec` (its own `app-cosmic-…scope`), with `launch_env`.
pub async fn desktop_exec(exec: String, extra: Vec<(String, String)>, app_id: Option<String>, terminal: bool);
/// The argv that runs `program args` in a scope of its own: ["systemd-run", "--user", "--scope",
/// "--collect", "--quiet", "--", program, args…].
pub fn scoped_argv(program: &str, args: &[String]) -> Vec<String>;
/// A helper (xdg-open, wl-copy, pw-play…): `scoped_argv`, `launch_env`, stdio null; the child goes to `reap`.
pub fn command(program: &str, args: &[String]);
/// One thread for every child: it keeps them and collects the ones that ended (on each arrival, and
/// once a second while any is left). No thread per process.
pub fn reap(child: std::process::Child);
```

- [ ] **Passo 1: testes que falham**

```rust
fn what_belongs_to_the_panel_or_to_systemd_is_not_passed_on() {                           // Foco de revisão 3
    let env = [("PATH", "/a"), ("WAYLAND_SOCKET", "9"), ("COSMIC_PANEL_SIZE", "M"), ("NOTIFY_SOCKET", "/x"),
        ("ICED_BACKEND", "tiny-skia"), ("LANG", "pt_BR.UTF-8"), ("MEMORY_PRESSURE_WATCH", "/y")];
    let out = session_env_filter(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let kept: Vec<(&str, &str)> = out.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(kept, [("LANG", "pt_BR.UTF-8"), ("PATH", "/a")]);                // sorted by name
}
fn the_reported_session_environment_wins_over_the_units_and_extra_wins_over_both()
fn a_helper_runs_in_a_scope_of_its_own() { assert_eq!(scoped_argv("xdg-open", &["/tmp".into()]),
    ["systemd-run","--user","--scope","--collect","--quiet","--","xdg-open","/tmp"]); }
fn ended_children_are_collected_without_a_thread_each()   // spawn 20 `true`; within 3 s none is a zombie; thread count grew by at most 1
```

- [ ] **Passo 2:** `TESTE shared::spawn` → FALHA. **Passo 3:** implementar. **Passo 4:** → 4 passed; `SUITE` +4.

### Task 14: popups no shell, lado do shell — FASE DE RISCO

**Onda:** 2B · **Depende de:** 8, 10, 11, 12, 13 · **Trabalhador:** sonnet high

**Files:** Modify: `src/bar/popups/host.rs`, `src/bar/popups/wayland.rs`, `src/bar/popups/mod.rs`,
`src/shell/app.rs`

**Interfaces:**
- Consome: `server::{ServerEvent, ConnId}`, `proto::{Hover, MenuRequest, AppletCmd}`, `surfaces::*`,
  `capture::{Scheduler, ThumbStore}`, `part::{Part, lift}`, `shared::spawn::desktop_exec`.
- Produz:

```rust
// src/bar/popups/host.rs
#[derive(Debug, Clone)] pub enum PopupCmd { Hover(Option<Hover>), Preview(Hover), Menu(MenuRequest), Dismiss }
// HostMsg::Command(PopupCommand) is replaced by:
HostMsg::Cmd { conn: u32, seq: u64, output: String, cmd: PopupCmd }
HostMsg::ConnGone(u32)
HostMsg::Wake                      // a `surfaces::Effect::Wake` came due
impl TaskbarPopups { pub fn hosted(core: cosmic::app::Core) -> Self; }
impl Part for TaskbarPopups { … }
/// What a command means to the machine (pure): Hover(Some) → Intent(Preview), Hover(None) →
/// Hide{kind: Some(Preview)}, Preview → Show(Preview), Menu → Show(Menu), Dismiss → Hide{kind: None}.
pub fn to_input(conn: u32, seq: u64, output: &str, cmd: &PopupCmd, now: Instant) -> surfaces::Input;
// src/shell/app.rs: Shell { popups: TaskbarPopups, … }; Msg::Popups(HostMsg); view_window(id) asks
// popups.owns(id); ServerEvent::Cmd with Hover/Preview/Menu/Dismiss → HostMsg::Cmd (output from that
// connection's Hello); ServerEvent::Gone → HostMsg::ConnGone.
```

- `host::run()` (o host avulso de `--taskbar-popups`) vira um aviso "now part of the shell" que devolve `Ok(())`;
  o modo sai na Task 51. `bar/popups/proto.rs` **não** é tocado aqui (é da Task 15/16).
- Mudanças em `host.rs`: saem `socket_subscription`, `pending`, `hide_gen`, `PREVIEW_OPEN`, `is_menu_open` como
  regra de descarte (era `host.rs:297`); as decisões vêm de `Surfaces::step` e viram tarefas: `Prewarm`/`Open` →
  `build_layer_surface` (prévia nasce com `fade` 0), `Retarget` → `set_margin`, `Reveal` → inicia o fade, `Close` →
  `destroy_layer_surface`, `Wake(t)` → `Task::perform(sleep_until(t))` → `HostMsg::Wake`. Capturas: `Scheduler` no
  lugar de `request_captures` + `PREVIEW_REFRESH`; o portão do worker é `scheduler.is_wanted(id)`; miniaturas em
  `ThumbStore`. `HostMsg::Exec` usa `shared::spawn::desktop_exec`. `HostMsg::TogglePin` grava em
  `tokio::task::spawn_blocking`. `LayerEvent::Unfocused/Focused` e `window::Event::Opened` só valem com
  `self.owns(id)` e viram `Input::Unfocused/Focused/Mapped`.
- O core do shell: definir aqui (a primeira parte a entrar) `AppType` e `auto_blur` de forma que prévia e menu de
  contexto fiquem **idênticos** aos de hoje (print antes/depois); registrar no ledger o que foi escolhido.

- [ ] **Passo 1: testes que falham** (em `host.rs`)

```rust
fn a_hover_is_an_intent_and_its_end_a_hide_of_previews_only()
    // to_input(1, 5, "DP-1", &PopupCmd::Hover(Some(h)), t) is Intent(Request{kind: Preview, token: Token{conn:1,seq:5}, output:"DP-1", key: h.app_id}, t)
    // to_input(1, 6, "DP-1", &PopupCmd::Hover(None), t) is Hide{conn:1, upto:6, kind: Some(Preview), at: t}
fn a_group_click_opens_now_and_a_right_click_asks_the_menu()
fn dismiss_hides_whatever_this_applet_opened()          // Hide{conn:1, upto: seq, kind: None, ..}
```

- [ ] **Passo 2:** `TESTE bar::popups` → FALHA. **Passo 3:** implementar. **Passo 4:** → 3 novos; `SUITE` +3.

### Task 15: applet da barra fala com o shell — FASE DE RISCO

**Onda:** 2B · **Depende de:** 8 (interfaces da 14 pela Task 2) · **Trabalhador:** sonnet high

**Files:**
- Create: `src/bar/shell_link.rs` · Modify: `src/bar/app.rs`, `src/bar/mod.rs` (`mod shell_link;`)
- `src/bar/popups/proto.rs` **não** é tocado: `PopupCommand`, `send_command` e `spawn_host` ficam sem uso até a
  Task 16 apagá-los (assim esta task e a 14 compilam uma sem a outra).

**Interfaces:**
- Consome: `shell::client::{subscription, ClientEvent, ClientHandle, own_env}`, `proto::*`.
- Produz:

```rust
// src/bar/shell_link.rs
pub fn hello(output: &str) -> Hello;                    // version PROTO_VERSION, client Taskbar, pid, env = client::own_env()
/// Pointer over an icon: with windows → Hover(Some); without, or leaving → Hover(None).
pub fn on_icon_hover(entered: bool, hover: Option<Hover>) -> AppletCmd;
// src/bar/app.rs: Taskbar gains `shell: Option<ClientHandle>`; Message gains `Shell(ClientEvent)`.
```

- Troca dos call-sites de `send_popup` (`app.rs:405`, que sai): `:822` e `:2228`, `:2346` → `Dismiss`; `:909` →
  `Menu(MenuRequest{…})`; `:1146` → `Hover(None)`; `:1166` → em `IconHover` manda `on_icon_hover(..)` **na entrada
  do ponteiro** (sai o `after(HOVER_OPEN, HoverSettled)`: o atraso de 280 ms agora é do shell), em `GroupClick`
  manda `Preview(hover)`. O campo `output` dos comandos sai (vai no `Hello`). Sem `shell` ainda (`Ready` não
  chegou), o comando espera numa `Vec` e é enviado no `Ready`.

- [ ] **Passo 1: testes que falham** (`shell_link.rs`)

```rust
fn the_hello_names_the_taskbar_and_its_screen()     // hello("DP-3"): client Taskbar, output "DP-3", version PROTO_VERSION, pid == std::process::id()
fn entering_an_app_with_windows_sends_its_hover_and_everything_else_clears_it()
    // on_icon_hover(true, Some(h)) == Hover(Some(h)); on_icon_hover(true, None) == Hover(None); on_icon_hover(false, Some(h)) == Hover(None)
```

- [ ] **Passo 2:** `TESTE bar::shell_link` → FALHA. **Passo 3:** implementar. **Passo 4:** → 2 novos; `SUITE` +2.

### Task 16: menu Iniciar no shell — FASE DE RISCO

**Onda:** 2C · **Depende de:** 14, 15 · **Trabalhador:** sonnet high

**Files:**
- Create: `src/shell/dbus.rs`, `src/shared/guards/mod.rs` (`#[cfg(test)]`) · Modify: `src/shell/mod.rs`,
  `src/shared/mod.rs`, `src/shell/app.rs`, `src/shell/ctl.rs`, `src/main.rs`, `src/start/mod.rs`,
  `src/start/menu.rs`, `src/start/menu/{application,service,start_button,launch}.rs`, `src/start/tools.rs`,
  `src/shared/overlay.rs`, `src/bar/popups/proto.rs` (saem `PopupCommand`, `socket_path`, `send_command`,
  `resolve_exe`, `spawn_host` e o teste `popup_command_roundtrips_json`, coberto por `shell::proto`; ficam
  `AnchorEdge`, `MenuAction` e as funções de layout com seus testes)

**Interfaces:**
- Produz:

```rust
// src/shell/dbus.rs — one connection of each kind for the whole shell
pub async fn session() -> zbus::Result<zbus::Connection>;
pub async fn system() -> zbus::Result<zbus::Connection>;
/// Serves `iface` at `path` on the shared session connection and asks for `name`
/// (ReplaceExisting | AllowReplacement). Losing the name later is reported, never fatal.
pub async fn serve<I: zbus::object_server::Interface>(name: &'static str, path: &'static str, iface: I) -> zbus::Result<()>;
// src/shell/ctl.rs
/// The old command lines as commands: `--menu` → Start(Toggle), `--tools` → Start(Tools), by any of
/// the program's names (`cosmic-taskbar`, `cosmic-ext-applet-start`).
pub fn legacy(program: &str, args: &[String]) -> Option<AppletCmd>;
// ctl verbs: "menu" → Start(Toggle), "ferramentas" → Start(Tools), "fechar-menu" → Start(Close)
// src/start/menu.rs
impl StartMenu { pub fn hosted(core: cosmic::app::Core) -> Self; }
impl Part for StartMenu { … }
// src/shell/app.rs: Shell { menu: StartMenu, … }; Msg::Menu(start::menu::Message);
// AppletCmd::Start(a) → Message::Toggle | Tools | Hide; `Shell::dismiss_others(owner)` closes the other parts.
```

- `src/main.rs`: `--menu` e `--tools` (por qualquer nome do programa) passam a `Mode::Ctl` e saem por
  `ctl::legacy` **sem** inicializar log, tokio ou iced (é o caminho da tecla Super). `start` (o botão) e
  `--show-desktop` ficam como estão.
- `start_button.rs`: clique → `ClientHandle::send(AppletCmd::Start(Toggle))`, clique direito → `Start(Tools)` (saem
  a thread, o D-Bus e o `spawn_clean(.., ["--menu"])`); o botão assina `shell::client::subscription`.
- `service.rs`: `dbus_service()` usa `shell::dbus::serve` (a interface `io.github.Aenes0.CosmicStart` continua,
  para atalhos antigos); `toggle_running`/`tools_running` saem. `tools.rs`: `Tool::Search` vira mensagem interna.
- `StartMenu`: `Unfocused`/teclado só com `self.owns(id)`; a superfície usa `surfaces::Surfaces` para
  toggle/confirmação/foco (kinds `Start` e `Tools`); `shared::overlay::dismiss_others` passa a ser chamada interna
  do shell (o D-Bus para outros processos sai). `backend::init_menu` não roda no shell (o backend é o do shell).
- Os lançamentos do menu (`launch.rs` `spawn`, `Tool::run`, `xdg-open`, `wl-copy`) passam por `shared::spawn`.

- [ ] **Passo 1: testes que falham**

```rust
// src/shell/ctl.rs
fn the_old_command_lines_still_mean_the_same() {
    assert_eq!(legacy("/x/cosmic-taskbar", &["--menu".into()]), Some(AppletCmd::Start(StartAction::Toggle)));
    assert_eq!(legacy("/x/cosmic-ext-applet-start", &["--tools".into()]), Some(AppletCmd::Start(StartAction::Tools)));
    assert_eq!(legacy("/x/cosmic-taskbar", &["taskbar".into()]), None);
}
// src/main.rs (substitui as asserções de --menu/--tools em the_first_argument_picks_the_part)
fn the_menu_shortcuts_are_the_minimal_client() {
    assert!(matches!(mode("cosmic-taskbar", Some("--menu")), Some(Mode::Ctl(_))));
    assert!(matches!(mode("/x/cosmic-ext-applet-start", Some("--tools")), Some(Mode::Ctl(_))));
    assert_eq!(mode("/x/cosmic-ext-applet-start", None), Some(Mode::Start));
}
// src/shared/guards/mod.rs (novo, cfg(test)): nenhum spawn direto no menu
fn the_menu_launches_only_through_the_one_launcher() {
    for src in [include_str!("../../start/menu/launch.rs"), include_str!("../../start/tools.rs"),
                include_str!("../../start/menu/application.rs")] { assert!(!src.contains("Command::new(")); }
}
```

- [ ] **Passo 2:** `TESTE ctl` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3 − 1
  (`popup_command_roundtrips_json`). Os testes de `main.rs` que afirmavam `--menu → Mode::Start` são reescritos,
  não afrouxados: o comportamento mudou de propósito.

**Conferência da Onda 2 (Diretor, jogo fechado, OK):** instalar; hover em 3 monitores; clique direito logo após
abrir/fechar outro menu; Super e Super+X; `systemctl --user kill -s KILL cosmic-taskbar-shell` com a prévia aberta
(a barra não some; a prévia volta no próximo hover); prints antes/depois da prévia, do menu de contexto e do Iniciar.

---

## Onda 3 — Central no shell

### Task 17: serviço de clipboard supervisionável

**Onda:** 3A · **Depende de:** 4 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/clipboard/service.rs`

**Interfaces:**
- Produz: `pub fn run(stop: crate::shell::supervisor::Stop) -> Result<(), String>` — o que `main()` faz hoje
  (`service.rs:266`), com cada `std::process::exit(1)` (`:280, :284, :292, :349, :652`) virando `Err(motivo)`; o
  laço Wayland usa `dispatch(Some(500 ms))` e sai com `Ok(())` quando `stop.requested()`; a thread do D-Bus termina
  junto. `main()` fica como `match run(Stop::default()) { Ok(()) => exit(0), Err(e) => { eprintln!(..); exit(1) } }`.

- [ ] **Passo 1: teste que falha** (no próprio arquivo)

```rust
#[test] fn only_the_old_entry_point_ends_the_process() {
    let src = include_str!("service.rs");
    assert_eq!(src.matches("process::exit(").count(), 2 + 1);   // the two in `main`, and this line
}
```

- [ ] **Passo 2:** `TESTE central::clipboard` → FALHA (acha 6). **Passo 3:** implementar. **Passo 4:** os testes
  existentes do clipboard passam; `SUITE` +1.

### Task 18: serviço de notificações supervisionável

**Onda:** 3A · **Depende de:** 4 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/notifications/service.rs`

**Interfaces:**
- Produz: `pub fn run(stop: Stop) -> Result<(), String>` — o runtime `current_thread` e o `run()` assíncrono de hoje
  (`service.rs:328-345`) sob `tokio::select!` com `stop.wait()`; perder `org.freedesktop.Notifications` **não**
  encerra: devolve `Err("name lost: …")` (o supervisor tenta de novo). `main()` como na Task 17.

- [ ] **Passo 1:** teste `only_the_old_entry_point_ends_the_process` (mesma forma: `2 + 1`).
- [ ] **Passo 2:** `TESTE central::notifications` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1.

### Task 19: painéis do Central como parte

**Onda:** 3A · **Depende de:** 10, 12, 16 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/panels/mod.rs`, `src/central/panels/service.rs`

**Interfaces:**
- Produz:

```rust
impl Panels { pub fn hosted(core: cosmic::app::Core) -> Self; }      // `in_shell = true`
impl Part for Panels { … }       // owns: the panel's surface, the toasts' and the OSD's
impl Panels { pub fn request(&mut self, which: PanelWhich, action: PanelAction, output: String) -> app::Task<Message>; }
impl Panels { pub fn tray(&mut self, action: TrayAction) -> app::Task<Message>; }   // does nothing until Task 22
```

- Com `in_shell`: `Message::Quit` só registra (sem `exit`); `Ready`/`Beat` não são assinados (o batimento é do
  shell); `dbus_service()` usa `shell::dbus::serve`; `Unfocused/Focused/Shown/Escape` só com `self.owns(id)`; o
  foco/confirmar/toggle do painel passa por `surfaces::Surfaces` (kind `Panel`), mantendo `JUST_CLOSED` (300 ms)
  como regra própria. O caminho antigo (`panels::run`) continua compilando até a Task 20.

- [ ] **Passo 1: teste que falha**

```rust
#[test] fn a_panel_request_from_the_socket_is_the_same_as_from_the_bus() {
    // pure helper `fn as_request(which: PanelWhich, action: &PanelAction, output: &str) -> Option<place::Request>`:
    // (Central, Open("wifi"), "DP-1") → Some(Request{which: Which::Central, output: "DP-1", page: Some("wifi")});
    // (Monitor, Toggle, "DP-3") → Some(Request{which: Which::Monitor, output: "DP-3", page: None}); (_, Close, _) → None
}
```

- [ ] **Passo 2:** `TESTE central::panels` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1.

### Task 20: Central no shell: integração — FASE DE RISCO

**Onda:** 3B · **Depende de:** 17, 18, 19 · **Trabalhador:** sonnet high

**Files:**
- Create: `src/shell/services.rs`, `src/shell/feed/mod.rs`, esqueletos `src/shell/feed/{sensors,central}.rs`
  (cada um com `pub fn start(_: &mut Services) {}`)
- Modify: `src/shell/mod.rs`, `src/shell/app.rs`, `src/shell/ctl.rs`, `src/central/mod.rs`,
  `src/central/panels/mod.rs` (saem `panels::run` e o `exit` de `Message::Quit`), `src/shared/guards/mod.rs`,
  `install.sh`, `data/central/io.github.Aenes0.CosmicCentral.{Clipboard,Notifications,Panels}.service.in`
- Delete: `data/central/central-{clipboard,notifications,panels}.service.in`

**Interfaces:**
- Produz:

```rust
// src/shell/services.rs
pub struct Services { /* supervisor handles */ }
impl Services { pub fn add(&mut self, handle: supervisor::Handle); pub fn restarts(&self) -> Vec<(&'static str, u32)>; }
/// Every background service of the shell, each under the supervisor: here "clipboard" and
/// "notifications"; later tasks add theirs to this one function.
pub fn start_all() -> Services;
// src/shell/app.rs: Shell { panels: Panels, services: Services, … }; Msg::Panels(panels::Message);
// AppletCmd::Panel{which, action} → panels.request(which, action, output of that connection);
// AppletCmd::Tray(a) → panels.tray(a).
// ctl verb: "painel <central|monitor> <alternar|abrir <página>|fechar>".
```

- `central/mod.rs`: `central --panels …` vira encaminhamento (`ctl` com `Panel`), `--clipboard` e
  `--notifications` imprimem "now part of the shell" e saem 0.
- Arquivos de ativação D-Bus: `Exec=@bindir@/cosmic-taskbar shell` e `SystemdService=cosmic-taskbar-shell.service`.
- `install.sh`: antes de reiniciar o shell, `systemctl --user disable --now central-clipboard central-notifications
  central-panels` e apaga os três `.service` de `$units`; a lista do laço de `enable/restart` perde os três.

- [ ] **Passo 1: testes que falham**

```rust
// src/shell/services.rs
fn losing_a_bus_name_restarts_the_service_and_nothing_else() {                             // Foco de revisão 4
    // a fake service that returns Err("name lost") twice then blocks until stopped, under supervisor::spawn with
    // min 10 ms: after 200 ms restarts() == 2 and a second service added to the same Services ran exactly once
}
// src/shared/guards/mod.rs
fn the_panels_never_end_the_process() {
    assert_eq!(include_str!("../../central/panels/mod.rs").matches("process::exit(").count(), 0);
}
```

- [ ] **Passo 2:** `TESTE shell::services` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +2;
  `sh -n install.sh`; `flatpak-spawn --host sh <WT>/tests/shell_units.sh`.

### Task 21: sensores: um amostrador, Monitor fino

**Onda:** 3C · **Depende de:** 20 · **Trabalhador:** sonnet high

**Files:**
- Modify: `src/shell/feed/sensors.rs`, `src/central/monitor/mod.rs`, `src/central/monitor/sample.rs` (derives)
- Delete: `src/central/monitor/gpu_share.rs` (e seus testes; declarar a contagem removida)

**Interfaces:**
- Produz:

```rust
// src/shell/feed/sensors.rs
/// How often to read: 1 s while the monitor's panel shows; else the settings' `poll_secs` (1..=30, 5 by
/// default) when some applet subscribed; `None` (do not read at all) with no panel and no subscriber.
pub fn interval(panel_open: bool, subscribers: usize, poll_secs: u64) -> Option<Duration>;
/// Registers the supervised service "sensors": `sample::reading(depth)` at `interval` (subscribers from
/// `server::handle().subscribers(Topic::Sensors)`), kept as the shell's one reading (`latest()`) and
/// published as Topic::Sensors with a growing rev.
pub fn start(services: &mut Services);
pub fn latest() -> Option<std::sync::Arc<sample::Reading>>;
pub fn set_panel_open(open: bool);
```

- `sample::Reading` e os tipos que carrega ganham `Serialize, Deserialize` (campo não serializável, se houver,
  recebe `#[serde(skip)]` com `Default`). O applet `Monitor` (não hospedado) assina `Topic::Sensors` por
  `shell::client::subscription`, não amostra mais (`Message::Tick` não chama `read()`), mostra a última leitura e
  "—" depois de 15 s sem leitura; os pedidos de painel (`monitor/mod.rs:897, 939`) viram `AppletCmd::Panel`. O
  `Monitor` hospedado lê `sensors::latest()` e avisa `sensors::set_panel_open(bool)` em `show_hosted`/`close_hosted`.
- `gpu_share.rs` sai: `sample.rs` deixa de ter `GpuSource` (quem lê a GPU é sempre o serviço) e os 5 testes de
  `pick_gpu` (`sample.rs:1047-1071`) saem com ele. `monitor::share_gpu` e `SHARE_GPU_EVERY` **ficam como no-op**
  (quem os chama é `panels/mod.rs`, da Task 22; a remoção final é da Task 51).

- [ ] **Passo 1: testes que falham**

```rust
fn nobody_watching_nothing_is_read() { assert_eq!(interval(false, 0, 5), None); }
fn the_panel_reads_every_second_and_the_bar_as_the_settings_say() {
    assert_eq!(interval(true, 0, 5), Some(Duration::from_secs(1)));
    assert_eq!(interval(false, 3, 5), Some(Duration::from_secs(5)));
    assert_eq!(interval(false, 1, 0), Some(Duration::from_secs(1)));
    assert_eq!(interval(false, 1, 99), Some(Duration::from_secs(30)));
}
fn a_reading_survives_the_feed() { /* serde_json roundtrip of a filled Reading: equal field by field */ }
```

- [ ] **Passo 2:** `TESTE feed::sensors` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3 − os testes de
  `gpu_share.rs` e os 5 de `pick_gpu` (listar no relatório).

### Task 22: estado do Central para o Canto fino — FASE DE RISCO

**Onda:** 3C · **Depende de:** 20 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/feed/central.rs`, `src/central/app.rs`, `src/central/background.rs`,
`src/central/panels/mod.rs`, `src/central/corner.rs`

**Interfaces:**
- Produz:

```rust
// src/shell/feed/central.rs
/// Everything the bar's corner draws, ready: exactly the fields of `central::app::App` that
/// `corner_view()` (app.rs:489) and the bar strip (app.rs:~700-760) read, plus the tray's items.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)] pub struct CornerState { … }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrayIcon { pub id: usize, pub key: Option<String>, pub title: String, pub icon_name: Option<String>,
                      pub pixmap: Option<(u32, u32, std::path::PathBuf)> }   // RGBA file under $XDG_RUNTIME_DIR/cosmic-taskbar/tray/
pub fn start(services: &mut Services);          // nothing to supervise here: publishing is driven by the Panels part
// src/central/app.rs
impl App {
    pub(crate) fn corner_state(&self) -> CornerState;     // the hosted Central's side
    pub(crate) fn apply_corner(&mut self, state: CornerState);   // the applet's side
}
```

- `Panels` (no shell) mantém a assinatura completa de `services::subscription()` e `lasting_subscription()` do
  `central` **sempre** (uma só leitura de rede/áudio/bateria/bandeja/mídia no sistema); a cada `update`, se
  `central.corner_state()` mudou, publica `Topic::Central` com `rev + 1`. Sai o temporizador `ShareGpu`.
- O `App` não hospedado (o do Canto e o applet Central avulso) assina `Topic::Central`, aplica `apply_corner`, e **não**
  assina mais serviços, bandeja, notificações, clipboard nem mídia; cliques: `service::open/toggle`
  (`app.rs:1206, 1252, 1820, 1843`) → `AppletCmd::Panel`; clique num ícone da bandeja → `AppletCmd::Tray`.
- Um só host StatusNotifier no sistema (o do shell), em vez de um por monitor. `Panels::tray(action)` (o stub
  da Task 19) passa a ativar o item. Os ícones simbólicos do sistema (volume, rede…) continuam por nome, pelo
  cache da libcosmic; só os pixmaps da bandeja viram arquivo.

- [ ] **Passo 1: testes que falham**

```rust
fn the_corner_state_survives_the_feed()             // serde_json roundtrip of CornerState::default() and of a filled one
fn applying_a_state_gives_the_same_state_back()     // app.apply_corner(s.clone()); assert_eq!(app.corner_state(), s)
fn an_unchanged_state_is_not_published_again()      // pure `fn changed(last: Option<&CornerState>, now: &CornerState) -> bool`
```

- [ ] **Passo 2:** `TESTE feed::central` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3.

**Conferência da Onda 3 (Diretor):** instalar; Central e Monitor abrem nos 3 monitores; notificação de teste
(`notify-send`) vira toast; copiar texto/imagem aparece no histórico; ícones do canto mudam (volume, rede);
bandeja: abrir menu de um app e **arrastar** um ícone na caixa (pendência de `gaps.md`: registrar o resultado);
`busctl --user list | grep -c Aenes0` mostra os nomes servidos por um só PID.

---

## Onda 4 — Alt+Tab e Logitech no shell

### Task 23: switcher como parte

**Onda:** 4A · **Depende de:** 12, 16 · **Trabalhador:** sonnet high

**Files:** Modify: `src/switcher/mod.rs`, `src/switcher/service.rs`

**Interfaces:**
- Produz: `impl SwitcherApp { pub fn hosted(core: app::Core) -> Self; pub fn act(&mut self, action:
  SwitcherAction) -> app::Task<Msg>; }` e `impl Part for SwitcherApp`. `act` cai nos mesmos ramos de
  `Msg::Dbus(DbusEvent::…)` (`mod.rs:410-426`). Hospedado: `DbusEvent::Quit` só registra, `Beat` não é assinado,
  `service::subscription()` usa `shell::dbus::serve` (a interface `io.github.Aenes0.CosmicSwitcher` continua para os
  atalhos `busctl` até a Task 49), teclado/foco só com `self.owns(id)`.
- `service.rs`: `pub fn as_action(cli: &CliAction) -> SwitcherAction` (a CLI `cosmic-taskbar switcher …` vira
  encaminhamento por `ctl` na Task 25).

- [ ] **Passo 1: teste que falha:** `the_command_line_and_the_socket_ask_the_same_thing` — para cada `CliAction`
  de `parse_cli_action`, `as_action` dá o `SwitcherAction` correspondente (Show com `reverse` e `output`,
  Overview, Hide).
- [ ] **Passo 2:** `TESTE switcher::service` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1.

### Task 24: serviço Logitech supervisionável

**Onda:** 4A · **Depende de:** 4 · **Trabalhador:** sonnet high

**Files:** Modify: `src/logi/mod.rs`

**Interfaces:**
- Produz: `pub fn run_supervised(stop: Stop) -> Result<(), String>` — o modo Daemon de `run` (`mod.rs:70`), com
  `event_loop.dispatch(Some(500 ms), ..)` em laço até `stop.requested()`, erros como `Err(texto)`. `run_service`
  (CLI: `--demo`, `--listar-nos`) fica. Com `panic = "unwind"`, o `GoneOnPanic` de `devices/node.rs:149` volta a
  valer: a thread de um nó que entra em pânico só derruba aquele nó — marcar as threads `hidraw-*` como
  supervisionadas (para o gancho da Task 4 não abortar).

- [ ] **Passo 1: teste que falha:** `the_daemon_leaves_when_asked` — `run_supervised` com `Stop` já pedido devolve
  `Ok(())` em menos de 1 s (usa o barramento privado de `test_bus.rs` para o `Notifier`).
- [ ] **Passo 2:** `TESTE logi` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1.

### Task 25: switcher e Logitech no shell: integração

**Onda:** 4B · **Depende de:** 23, 24 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/app.rs`, `src/shell/services.rs`, `src/shell/ctl.rs`, `src/shell/mod.rs`,
`src/switcher/mod.rs` (saem `run` e o `exit` de `DbusEvent::Quit`), `src/main.rs`, `src/shared/guards/mod.rs`,
`install.sh`, `data/switcher/io.github.Aenes0.CosmicSwitcher.service.in`
· Create (esqueletos vazios das Ondas 5A–5C, com as linhas `mod`): `src/shell/{outputs,windows,guardian,state}.rs`
· Delete: `data/switcher/cosmic-switcher.service.in`, `data/logi/logi-osd.service`

**Interfaces:**
- Produz: `Shell { switcher: SwitcherApp, … }`, `Msg::Switcher(switcher::Msg)`, `AppletCmd::Switcher(a)` →
  `switcher.act(a)`; `services::start_all` ganha `"logi"` (`logi::run_supervised`); verbo `ctl switcher
  <mostrar|voltar|visao|fechar> [saída]` (`mostrar` = `Show{reverse:false}`, `voltar` = `Show{reverse:true}`);
  `cosmic-taskbar switcher …` e `cosmic-taskbar logi` (sem flags) encaminham/avisam e saem 0.
- `install.sh`: `disable --now cosmic-switcher logi-osd`, apaga `cosmic-switcher.service` de `$units` e
  `~/.config/systemd/user/logi-osd.service`; o laço de `enable/restart` deixa de existir (só o shell). A regra udev
  e `config.exemplo` do logi continuam instalados.

- [ ] **Passo 1: testes que falham** (`ctl.rs`): `ctl switcher mostrar DP-1` → `Switcher(Show{reverse:false,
  output:"DP-1"})`; `voltar` → `reverse:true`; sem saída usa `COSMIC_ACTIVE_OUTPUT`. Em `guards/mod.rs`:
  `the_switcher_never_ends_the_process` (`switcher/mod.rs` sem `process::exit(`).
- [ ] **Passo 2:** `TESTE shell::ctl` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3; `sh -n install.sh`.

**Conferência da Onda 4 (Diretor):** Alt+Tab (ainda por `busctl`) e `cosmic-taskbar ctl switcher mostrar`; aviso
de um dispositivo Logitech (ligar/desligar); `pgrep -fc 'cosmic-taskbar (switcher|logi|central --)'` → 0.

---

## Onda 5 — monitores e janelas

### Task 26: identidade de saída e mapa janela→saída (`src/shell/outputs.rs`)

**Onda:** 5A · **Depende de:** 25 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/outputs.rs`

**Interfaces:**
- Produz:

```rust
pub const GUARD_IGNORE: Duration = Duration::from_secs(5);
pub const RACE_WINDOW: Duration = Duration::from_secs(2);
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Edid { pub make: String, pub model: String, pub serial: Option<String> }
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputId { pub name: String, pub edid: Option<Edid> }
/// `edid` is None when make and model are empty or generic ("Unknown", "Generic", "0x0000", all
/// zeros): then only the name identifies the output.
pub fn identity(name: &str, make: &str, model: &str, serial: Option<&str>) -> OutputId;
/// Same connector name and, when both have one, the same EDID.
pub fn same_output(a: &OutputId, b: &OutputId) -> bool;
/// Serial number (bytes 12..16, little-endian, non-zero) of a raw EDID block.
pub fn parse_edid_serial(edid: &[u8]) -> Option<String>;
#[derive(Debug, Default, Serialize, Deserialize)] pub struct WindowMap { … }
impl WindowMap {
    /// Where each window is now (its first output): remembered as its home while that output is alive.
    pub fn observe(&mut self, windows: &[(String, Vec<String>)], alive: &[OutputId], now: SystemTime);
    /// `gone` left: the windows whose home it was — or that left it less than RACE_WINDOW ago — are
    /// kept as belonging to it. Returns how many.
    pub fn output_gone(&mut self, gone: &OutputId, now: SystemTime) -> usize;
    /// `back` returned: every window kept for it that still exists, wherever it is now (moved by
    /// hand or not); windows first seen after it left are not in the list. Each is handed out once.
    pub fn output_back(&mut self, back: &OutputId, existing: &[String]) -> Vec<String>;
    pub fn forget(&mut self, window: &str);
}
/// A new login gets a new key: the map of another session is thrown away.
pub fn session_key(wayland_socket_modified: SystemTime, session_id: &str) -> String;
pub fn load(json: &str, key: &str) -> WindowMap;          // empty when the key differs or the JSON is bad
pub fn save(map: &WindowMap, key: &str) -> String;
```

- [ ] **Passo 1: testes que falham** (Foco de revisão 5)

```rust
fn an_empty_or_generic_edid_leaves_only_the_name()      // identity("HDMI-A-1","","",None).edid == None; ("DP-1","Unknown","0x0000",..) == None
fn the_same_plug_with_another_monitor_is_another_output()   // DP-1/Dell A vs DP-1/LG B → !same_output
fn a_generic_edid_matches_by_name_alone()               // HDMI-A-1 (None) vs HDMI-A-1 (None) → same; vs HDMI-A-1 with EDID → same
fn three_equal_monitors_are_told_apart_by_plug_and_serial()
fn windows_go_back_to_the_output_that_returned()        // observe a,b on DP-3; gone(DP-3)==2; observe a,b on DP-1; back(DP-3, [a,b]) == [a,b]
fn a_window_moved_by_hand_meanwhile_goes_back_too()
fn a_window_opened_after_the_output_left_stays_where_it_is()
fn a_window_that_changed_output_just_before_the_removal_still_counts()   // observe on DP-3 at t; observe on DP-1 at t+300ms; gone(DP-3) at t+400ms → 1
fn a_window_that_left_long_before_does_not_count()      // same with 5 s → 0
fn a_different_monitor_on_the_same_plug_gets_nothing_back()
fn a_returned_window_is_handed_out_once()               // back twice → second is empty (a flapping monitor moves nothing twice)
fn a_closed_window_is_not_returned()
fn another_sessions_map_is_discarded()                  // load(save(&m, "k1"), "k2") is empty; load("garbage", "k1") is empty
fn the_serial_comes_from_bytes_12_to_16()               // a 128-byte block with bytes 12..16 = 78 56 34 12 → Some("12345678"); zeros → None; short → None
```

- [ ] **Passo 2:** `TESTE shell::outputs` → FALHA. **Passo 3:** implementar. **Passo 4:** → 14 passed; `SUITE` +14.

### Task 27: lista única de janelas e guardião (`src/shell/windows.rs`) — FASE DE RISCO

**Onda:** 5B · **Depende de:** 4, 11, 26 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/windows.rs`, `src/shell/guardian.rs`, `src/switcher/wayland.rs` (o guardião sai)

**Interfaces:**
- Produz:

```rust
// src/shell/windows.rs
#[derive(Debug, Clone, PartialEq)] pub struct Win { pub id: String, pub app_id: String, pub title: String,
    pub active: bool, pub minimized: bool, pub outputs: Vec<String>, pub workspaces: Vec<String>,
    pub on_active_workspace: bool }
#[derive(Debug, Clone, PartialEq)] pub struct Out { pub id: outputs::OutputId, pub logical_size: Option<(i32, i32)> }
#[derive(Debug, Clone, PartialEq, Default)] pub struct Snapshot { pub rev: u64, pub windows: Vec<Win>, pub outputs: Vec<Out>,
    pub tiling: Option<bool> }                          // the active workspace's tiling, for the Central
pub enum Cmd { Activate(String), Toggle(String), Minimize(String), Close(String), CloseMany(Vec<String>),
    MinimizeAll, SetTiling(bool), MoveToOutput { window: String, output: String }, Capture(Vec<String>),
    Token { app_id: String, reply: tokio::sync::oneshot::Sender<Option<String>> }, Ignore { window: String, until: Instant } }
#[derive(Clone, Default)] pub struct CmdTx(/* Arc<Mutex<Option<calloop::channel::Sender<Cmd>>>> */);
impl CmdTx { pub fn send(&self, cmd: Cmd) -> bool; }   // false while the service is between restarts
/// The one Wayland worker of the shell (toplevel info and manager, ext-workspace, outputs, seat,
/// activation, capture). Publishes a Snapshot when something changed — `watch` keeps only the newest,
/// so a slow UI never blocks this loop. Returns Err on any dispatch or flush error (the supervisor
/// reconnects). Thumbnails go to `thumb`.
pub fn service(stop: Stop, snapshots: tokio::sync::watch::Sender<Arc<Snapshot>>, cmds: CmdTx,
               thumb: impl Fn(String, Option<image::RgbaImage>) + Send + Sync + 'static) -> Result<(), String>;
/// Which window `Toggle` minimizes instead of raising: the active one, unless it was raised from
/// another output's bar less than ACTIVATE_GRACE (8 s) ago.
pub fn toggle_minimizes(active: bool, raised_elsewhere_at: Option<Instant>, now: Instant) -> bool;
// src/shell/guardian.rs — moved from switcher/wayland.rs, with its 5 tests
pub(crate) fn pick_rescue_target<W: Eq + Hash, O: Eq + Hash>(…) -> Option<usize>;   // same signature as today (wayland.rs:136)
pub const RESCUE_DEBOUNCE: Duration; pub const RESCUE_TTL: Duration; pub const RESCUE_SETTLE: Duration;   // 1 s, 30 s, 500 ms
/// Whether the guardian leaves `window` alone now (it was just returned to its output).
pub fn ignored(ignore: &HashMap<String, Instant>, window: &str, now: Instant) -> bool;
```

- O laço é o de `switcher/wayland.rs:445-452` (com `maybe_enforce_single_workspace`), mais: `Cmd::MoveToOutput`
  usa `move_to_ext_workspace(toplevel, área ativa da saída, saída)` (versão ≥ 4, como o guardião); `Cmd::Ignore`
  preenche o mapa lido por `ignored`; o serial do EDID é lido de `/sys/class/drm/card*-<nome>/edid` **nesta
  thread** e passado a `outputs::identity`. Nenhum `block_on`. `conn.flush()` com erro devolve `Err`.
- `switcher/wayland.rs` perde o guardião (`:118-294` e os gatilhos `schedule_rescue`), mantendo sua lista até a
  Task 37.

- [ ] **Passo 1: testes que falham**

```rust
// windows.rs
fn the_active_window_minimizes_unless_it_was_just_raised_from_another_bar() {
    assert!(toggle_minimizes(true, None, now));
    assert!(!toggle_minimizes(false, None, now));
    assert!(!toggle_minimizes(true, Some(now - 3 s), now));
    assert!(toggle_minimizes(true, Some(now - 9 s), now));
}
fn a_command_sent_between_restarts_is_reported_not_lost_in_silence() { assert!(!CmdTx::default().send(Cmd::MinimizeAll)); }
// guardian.rs
fn a_window_just_returned_is_left_alone_until_its_time_is_up()     // ignored(.., now) true before `until`, false after, false for others
```

- [ ] **Passo 2:** `TESTE shell::windows` → FALHA. **Passo 3:** implementar (os 5 testes de `pick_rescue_target`
  mudam de arquivo, sem mudar). **Passo 4:** `SUITE` +3.

### Task 28: devolução de janelas e partes que reagem a saídas — FASE DE RISCO

**Onda:** 5C · **Depende de:** 26, 27 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/state.rs`, `src/shell/app.rs`, `src/shell/services.rs`, `src/shell/part.rs`,
`src/shell/mod.rs`, `src/shell/feed/mod.rs`, `src/shared/mod.rs`
· Create (esqueletos vazios da Onda 6A, com as linhas `mod`): `src/shared/texts.rs`, `src/shared/design/mod.rs`,
`src/shell/{apps,icons,pinned}.rs`, `src/shell/feed/taskbar.rs`

**Interfaces:**
- Produz:

```rust
// src/shell/state.rs — what every part and service of the shell shares
pub struct Shared { pub windows: tokio::sync::watch::Receiver<Arc<windows::Snapshot>>, pub win_cmds: windows::CmdTx,
    pub thumbs: Arc<std::sync::RwLock<capture::ThumbStore>>, pub capture: Arc<std::sync::Mutex<capture::Scheduler<String>>> }
pub fn init(shared: Shared); pub fn get() -> &'static Shared;         // OnceLock; `get` before `init` panics with a clear message
/// What changed between two snapshots' outputs.
pub fn outputs_diff(before: &[windows::Out], after: &[windows::Out]) -> (Vec<outputs::OutputId>, Vec<outputs::OutputId>);   // (gone, back)
// src/shell/part.rs — two new methods, both with a default that does nothing
trait Part { fn windows_changed(&mut self, snapshot: &Arc<windows::Snapshot>) -> app::Task<Self::Message>;
             fn thumb_changed(&mut self, window: &str) -> app::Task<Self::Message>; }
// src/shell/app.rs: Msg::Windows(Arc<Snapshot>), Msg::Thumb(String)
```

- `services::start_all` ganha `"windows"` (`windows::service`). `Shell` em `Msg::Windows`: `WindowMap::observe`;
  para cada saída em `gone` → `output_gone`; para cada em `back` → `output_back(..)` e, por janela, `Cmd::Ignore
  { until: now + GUARD_IGNORE }` **antes** de `Cmd::MoveToOutput`; grava o mapa em
  `$XDG_RUNTIME_DIR/cosmic-taskbar/window-map.json` (fora da UI: `spawn_blocking`, no máximo 1×/s) com
  `session_key(mtime de $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY, $XDG_SESSION_ID)`; carrega na `init`. Depois repassa
  `windows_changed` a cada parte. `surfaces::Input::OutputGone` é enviado às partes para a saída que sumiu.

- [ ] **Passo 1: testes que falham**

```rust
fn an_output_that_left_and_one_that_came_are_told_apart()   // before [A,B], after [B,C] → (gone [A], back [C])
fn the_same_outputs_in_another_order_changed_nothing()
fn a_monitor_swapped_on_the_same_plug_is_one_gone_and_one_back()
```

- [ ] **Passo 2:** `TESTE shell::state` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3.

**Conferência da Onda 5 (Diretor, com o usuário):** desligar e religar um monitor (e `cosmic-randr`): as janelas
voltam, inclusive uma movida à mão; uma aberta depois fica; o journal mostra a devolução e nenhuma briga com o
guardião (`journalctl --user -u cosmic-taskbar-shell | grep -c "guardian: moving"` não cresce nos 5 s seguintes).

---

## Onda 6 — um só design, um só carregamento

### Task 29: sistema de design (`src/shared/design/`) e catraca de literais

**Onda:** 6A · **Depende de:** 28 · **Trabalhador:** sonnet high

**Files:**
- Create: `src/shared/design/tokens.rs`, `src/shared/design/components.rs`, `src/shared/design/preview_card.rs`
  (o conteúdo de `shared/preview_card.rs`, movido), `src/shared/guards/{bar,popups,menu,switcher,corner,central}.rs`
- Modify: `src/shared/design/mod.rs`, `src/shared/tokens.rs` e `src/shared/preview_card.rs` (viram `pub use` de
  `design::…`, para nenhum chamador mudar agora), `src/shared/guards/mod.rs`

**Interfaces:**
- Produz:

```rust
// design/tokens.rs: o que shared/tokens.rs tem hoje (POPUP_RADIUS 12.0, HAIRLINE_WIDTH 1.0, FOCUS_SETTLING 150 ms,
// popup_shadow, menu_shadow, scaled_duration), CARD_RADIUS = 10.0 (preview_card::RADIUS), e um token por
// papel para cada valor que as superfícies do shell usam hoje — MESMO valor, nenhum pixel muda:
pub const SPRING_SNAPPY: (f32, f32) = (680.0, 52.0);       // stiffness, damping (bar/popups/host.rs)
// design/components.rs
pub enum Box { Popup, Menu, Card }
/// The container style of a floating surface: radius, hairline border, shadow, background from the theme.
pub fn surface_box(kind: Box) -> cosmic::theme::Container;
/// One row of a context menu: optional icon, label, hover and press states (what `menu_button` +
/// `with_icon` of bar/popups/host.rs build today).
pub fn menu_item<'a, M: Clone + 'a>(icon: Option<cosmic::widget::icon::Handle>, label: impl Into<String>, on_press: M) -> cosmic::Element<'a, M>;
pub use super::preview_card::{card as preview_card, CardParams, Picture};
// shared/guards/mod.rs
/// Lines of `src` that fix a radius, a shadow blur or a colour by hand: `radius: <digit>`,
/// `blur_radius: <digit>`, `Color::from_rgb`.
pub fn style_literals(src: &str) -> usize;
/// Reads each file (path under `src/`, from CARGO_MANIFEST_DIR) and names the ones over their number.
pub fn over(table: &[(&str, usize)]) -> Vec<String>;
// shared/guards/{bar,popups,menu,switcher,corner,central}.rs — one per area, each with
/// (file, how many it may have). Only goes down: the task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[ /* os arquivos daquela área e a contagem de hoje (abaixo) */ ];
#[test] fn no_file_has_more_hand_made_style_than_it_had() { assert_eq!(over(STYLE_LITERALS), Vec::<String>::new()); }
```

- Contagem de hoje (conferir com a própria função; 26 arquivos, 100 linhas): **bar** `bar/app.rs` 2 ·
  **switcher** `switcher/view.rs` 4 · **menu** (`start/menu/`) `drag_glue.rs` 2, `group_ui.rs` 3, `pages.rs` 1,
  `popup.rs` 2, `preview_card.rs` 3, `search.rs` 2, `start_button.rs` 1, `style.rs` 4, `tiles.rs` 3,
  `uninstall_ui.rs` 6 · **central** (`central/`) `app.rs` 5, `calendar.rs` 1, `pages.rs` 12, `widgets.rs` 7,
  `monitor/chart.rs` 1, `monitor/dots.rs` 2, `monitor/panels.rs` 6, `monitor/weather/scene.rs` 1,
  `monitor/weather/view.rs` 8, `notifications/config.rs` 4, `notifications/toast.rs` 14,
  `tray/components/view.rs` 1 · **shared** `preview_card.rs` 1, `tokens.rs` 4 (viram `design/`: só
  `design/tokens.rs` fica com números). **popups** e **corner** nascem com a tabela vazia (já usam tokens); os
  arquivos existem para as guardas das Tasks 35 e 38.

- [ ] **Passo 1: testes que falham**

```rust
fn a_literal_radius_shadow_or_colour_is_counted()   // style_literals("radius: 8.0.into(),\nblur_radius: 16.0,\nColor::from_rgba(0.,0.,0.,0.4)\nradius: R,") == 3
fn no_file_has_more_hand_made_style_than_it_had()   // one per area file (6), as above
fn among_the_shared_files_only_the_tokens_have_numbers()   // over(&[(every src/shared/**/*.rs but design/tokens.rs, 0)]) is empty
fn the_old_paths_still_name_the_same_tokens()       // shared::tokens::POPUP_RADIUS == design::tokens::POPUP_RADIUS == 12.0
```

- [ ] **Passo 2:** `TESTE shared::guards` → FALHA. **Passo 3:** implementar. **Passo 4:** → 9 novos; os 2 testes de
  `shared/tokens.rs` e os 9 de `shared/preview_card.rs` continuam (movidos com o código); `SUITE` +9.

### Task 30: textos comuns (`src/shared/texts.rs`)

**Onda:** 6A · **Depende de:** 28 · **Trabalhador:** sonnet medium

**Files:** Modify: `src/shared/texts.rs`, `src/bar/texts.rs`, `src/start/texts.rs`

**Interfaces:**
- Produz: `pub struct Common { pub untitled, pub close_window, pub close_all_windows: &'static str }`,
  `pub const PT: Common`, `pub const EN: Common` e `pub fn common() -> &'static Common` (pt/en por
  `shared::locale::portuguese()`). Em `bar::texts` e `start::texts` os campos `untitled`, `close_window` e
  `close_all`/`close_all_windows` continuam existindo, mas o valor vem de `shared::texts::{PT, EN}` (nenhuma
  string repetida, nenhum chamador muda).

- [ ] **Passo 1: teste que falha:** `the_common_words_are_the_ones_both_had` — PT: "Sem título", "Fechar janela",
  "Fechar todas as janelas"; EN: "Untitled", "Close window", "Close all windows".
  E `the_bar_and_the_menu_say_the_common_words` (`bar::texts::PT.untitled == shared::texts::PT.untitled`, idem
  para o menu e para EN).
- [ ] **Passo 2:** `TESTE shared::texts` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +2.

### Task 31: índice de apps e ícones pré-rasterizados

**Onda:** 6A · **Depende de:** 4, 28 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/apps.rs`, `src/shell/icons.rs`, `src/start/menu/icon_raster.rs` (`prerender` vira
`pub(crate)`), `src/start/menu/load_icons.rs` (`apps_signature` vira `pub(crate)`)

**Interfaces:**
- Produz:

```rust
// src/shell/apps.rs
#[derive(Debug, Clone, PartialEq)] pub struct AppEntry { pub id: String, pub name: String, pub icon: String,
    pub exec: Option<String>, pub terminal: bool, pub actions: Vec<MenuAction>, pub wm_class: Option<String>,
    pub path: PathBuf, pub prefers_discrete_gpu: bool }
#[derive(Debug, Clone, Default)] pub struct AppIndex { pub rev: u64, pub entries: Arc<Vec<AppEntry>> }
impl AppIndex {
    pub fn by_id(&self, id: &str) -> Option<&AppEntry>;
    /// The entry of a window's app_id: exact id, then case-insensitive, then StartupWMClass, then the
    /// last dotted segment (the rules of start/menu/load.rs::app_for_id and bar's find_desktop_entry_for_toplevel).
    pub fn for_window(&self, app_id: &str) -> Option<&AppEntry>;
}
/// Supervised service "apps": loads once, then again 500 ms after the last inotify event on any
/// application directory (rustix inotify), and only publishes when `apps_signature()` changed.
pub fn service(stop: Stop, publish: tokio::sync::watch::Sender<AppIndex>) -> Result<(), String>;
// src/shell/icons.rs
pub const ICONS_MAX_BYTES: u64 = 32 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)] pub struct IconRef { pub path: PathBuf, pub px: u16 }
pub fn dir() -> PathBuf;                                              // $XDG_RUNTIME_DIR/cosmic-taskbar/icons
pub fn key(icon: &str, px: u16, theme_signature: u64) -> String;      // file name: 16 hex digits + "-<px>.cti"
pub fn encode(w: u16, h: u16, rgba: &[u8]) -> Vec<u8>;                // b"CTI1", w, h (LE), pixels
pub fn decode(bytes: &[u8]) -> Option<(u16, u16, &[u8])>;             // None unless the length is exactly 8 + w*h*4
/// Background only: resolves and rasterizes `icon` at `px` unless the file is already there.
pub fn ensure(icon: &str, px: u16) -> Option<IconRef>;
/// Applet side: the file as an image handle; each path is read once per process.
pub fn load(icon: &IconRef) -> Option<cosmic::widget::image::Handle>;
```

- [ ] **Passo 1: testes que falham**

```rust
fn a_window_finds_its_app_by_id_case_class_or_last_segment()   // entries: "org.gnome.Nautilus", "brave-browser" (wm_class "Brave-browser"), "com.x.Foo"
fn an_unknown_window_has_no_entry()
fn an_icon_file_survives_and_a_truncated_one_is_refused()      // decode(&encode(2,1,&[1;8])) == Some((2,1,&[1;8])); decode(&bytes[..9]) == None; decode(b"XXXX…") == None
fn the_key_changes_with_size_and_theme()
fn asking_twice_rasterizes_once()                               // ensure() twice for a fixture SVG in tests/fixtures → same IconRef, file mtime unchanged
```

- [ ] **Passo 2:** `TESTE shell::apps` e `shell::icons` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +5.

### Task 32: fixados com um só dono (`src/shell/pinned.rs`)

**Onda:** 6A · **Depende de:** 4, 28 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shell/pinned.rs`

**Interfaces:**
- Produz:

```rust
#[derive(Debug, Clone, PartialEq, Default)] pub struct Pinned { pub bar: Vec<String>, pub menu: Vec<String> }
#[derive(Debug, Clone, PartialEq)] pub enum Edit { PinBar(String), UnpinBar(String), ReorderBar(Vec<String>),
    PinMenu(String), UnpinMenu(String), SetMenu(Vec<String>) }
/// Pure: never a duplicate; unpinning what is not pinned changes nothing; a reorder keeps exactly the
/// ids that were pinned (unknown ids dropped, missing ones kept at the end in their old order).
pub fn apply(pinned: &Pinned, edit: &Edit) -> Pinned;
/// Supervised service "pinned", the only reader and writer of the two keys: the bar's
/// (`com.system76.CosmicAppList` v1 `favorites`) and the menu's (`io.github.Aenes0.CosmicStart.Menu` v1
/// `pinned`). Watches both (cosmic-config), applies edits off the UI thread, publishes on change.
pub fn service(stop: Stop, publish: tokio::sync::watch::Sender<Pinned>, edits: std::sync::mpsc::Receiver<Edit>) -> Result<(), String>;
```

- **Decisão registrada (ver Divergências 5 e Perguntas):** as duas listas continuam distintas (hoje 5 × 17, e o
  menu diz "Fixar no Iniciar"); o que se unifica é o dono. Se o usuário escolher lista única, esta task ganha
  `Edit::Merge` e uma migração (barra primeiro, depois os do menu que faltam), nada mais muda nas outras.

- [ ] **Passo 1: testes que falham**

```rust
fn pinning_twice_pins_once()
fn unpinning_what_is_not_pinned_changes_nothing()
fn a_reorder_keeps_exactly_what_was_pinned()        // bar [a,b,c]; ReorderBar([c,a,x]) → [c,a,b]
fn the_two_lists_do_not_touch_each_other()          // PinMenu(z) leaves bar; UnpinBar(a) leaves menu
```

- [ ] **Passo 2:** `TESTE shell::pinned` → FALHA. **Passo 3:** implementar. **Passo 4:** → 4 passed; `SUITE` +4.

### Task 33: estado pronto da barra (`src/shell/feed/taskbar.rs`) — FASE DE RISCO

**Onda:** 6B · **Depende de:** 27, 28, 31, 32 · **Trabalhador:** sonnet high

**Files:**
- Modify: `src/shell/feed/taskbar.rs`, `src/shell/state.rs`, `src/shell/services.rs`, `src/shell/app.rs`,
  `src/shell/mod.rs`, `src/bar/mod.rs`, `src/bar/app.rs` (só o `use`)
- Move: `src/bar/launcher_entry.rs` → `src/shell/badges.rs` (o applet deixa de assinar D-Bus; `bar/mod.rs` perde
  o `mod`; `bar/app.rs` passa a importar `crate::shell::badges::{Badge, Badges}` até a Task 34)

**Interfaces:**
- Produz:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct BarWin { pub id: String, pub title: String, pub active: bool, pub minimized: bool }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct BarItem { pub id: u32, pub app_id: String,
    pub original_app_id: String, pub name: String, pub icon_name: String, pub icon: Option<icons::IconRef>,
    pub pinned: bool, pub windows: Vec<BarWin>, pub count: Option<i64>, pub progress: Option<f64>, pub urgent: bool,
    pub exec: Option<String>, pub terminal: bool, pub actions: Vec<MenuAction> }
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)] pub struct BarState { pub items: Vec<BarItem> }
/// The same app keeps the same id for the life of the shell (the applet's animations hang on it).
#[derive(Default)] pub struct Ids { … }
impl Ids { pub fn of(&mut self, app_id: &str) -> u32; }
pub enum Filter { All, ActiveWorkspace, ConfiguredOutput }        // bar/config.rs::ToplevelFilter, None = All
/// Pure. Pinned apps first, in their order, with or without windows; then running apps not pinned, in
/// the order their first window appeared. Windows filtered for `output` as bar/app.rs:777 does today.
pub fn build(snapshot: &windows::Snapshot, apps: &apps::AppIndex, pinned_bar: &[String], badges: &badges::Badges,
             output: &str, filter: Filter, icon_px: u16, ids: &mut Ids) -> BarState;
```

- `state::Shared` ganha `apps: watch::Receiver<AppIndex>`, `pinned: watch::Receiver<Pinned>`, `pin_edits:
  Sender<pinned::Edit>`; `services::start_all` ganha `"apps"`, `"pinned"`, `"badges"`, `"gpus"` (switcheroo, uma vez).
- `Shell`: a cada mudança de janelas/apps/fixados/badges, para cada conexão `Client::Taskbar` assinante de
  `Topic::Bar`, `build(..)` com a saída e o `Geometry.icon_px` daquela conexão; publica só se diferente do último
  enviado a ela. Trata `AppletCmd::Window(a)` → `windows::Cmd` (com `toggle_minimizes`), `Launch` →
  `windows::Cmd::Token` + `shared::spawn::desktop_exec` (GPU preferida como `bar/app.rs:3122-3134`), `Pin(a)` →
  `pinned::Edit`, `ShowDesktop` → `windows::Cmd::MinimizeAll`. Ícones: `icons::ensure` em `spawn_blocking`; o item sai com `icon: None` e é republicado quando
  o arquivo existe.

- [ ] **Passo 1: testes que falham**

```rust
fn pinned_apps_come_first_in_their_order_even_without_windows()
fn a_running_app_that_is_not_pinned_comes_after_in_order_of_appearance()
fn a_pinned_app_with_windows_is_one_item_not_two()
fn windows_of_another_screen_are_left_out_only_when_the_filter_says_so()   // ConfiguredOutput vs All
fn windows_of_an_inactive_workspace_are_left_out_under_active_workspace()
fn a_window_whose_app_id_changes_moves_to_the_other_item()
fn an_app_without_desktop_entry_still_has_an_item()         // name == app_id, icon_name == app_id
fn the_same_app_keeps_its_id_across_builds()
fn badges_reach_their_item()                                // count, progress, urgent from Badges
fn a_state_survives_the_feed()                              // serde_json roundtrip
```

- [ ] **Passo 2:** `TESTE feed::taskbar` → FALHA. **Passo 3:** implementar. **Passo 4:** → 10 passed; `SUITE` +10.

### Task 34: applet da barra fino — FASE DE RISCO

**Onda:** 6C · **Depende de:** 33 · **Trabalhador:** sonnet high

**Files:**
- Modify: `src/bar/app.rs`, `src/bar/shell_link.rs`, `src/bar/mod.rs`, `src/bar/config.rs`,
  `src/shared/guards/bar.rs` (as entradas de `bar/*` em `STYLE_LITERALS` vão a 0)
- Create: `src/bar/view.rs`, `src/bar/dnd.rs` (o que sobra de `app.rs`, dividido; cada arquivo < 800 linhas)
- Delete: `src/bar/wayland_handler.rs`, `src/bar/wayland_subscription.rs` (e os 4 testes de `wayland_handler.rs`)

**Interfaces:**
- Consome: `feed::taskbar::{BarState, BarItem}`, `icons::load`, `proto::*`.
- Produz:

```rust
// src/bar/shell_link.rs
/// What a click on an item asks of the shell: left with no window → Launch; left with one → Window(Toggle);
/// left with several → Preview; middle → Launch (a new window); right → Menu.
pub fn click(item: &BarItem, button: iced::mouse::Button, hover: Hover, menu: MenuRequest) -> AppletCmd;
pub fn hover_of(item: &BarItem, anchor: AnchorEdge, icon_center: f32) -> Option<Hover>;     // None without windows
pub fn menu_of(item: &BarItem, anchor: AnchorEdge, icon_center: f32) -> MenuRequest;
```

- O applet: assina `Topic::Bar`, manda `Geometry` quando o tamanho do ícone muda, desenha `BarState`. Saem de
  `app.rs`: a conexão Wayland própria, `update_desktop_entries` (`:771`) e `find_desktop_entry_for_toplevel`, todo
  `Config::new` (`:1330, :2290, :2305, :2530, :2545`), `watch_config`, GPUs, tokens de ativação, o código morto de
  popup (`Popup`, `PopupType`, ramos de `view_window`, `PreviewHover`, `ClosePopup`, `preview_*`, `menu_fade*`).
  Ficam locais: `fx`, `zoomed`, `anim`, DnD (reordenar → `Pin(ReorderBar(ids))`; soltar um `.desktop` →
  `Pin(PinBar(id))`), `icon_screen_center`. Itens comparados por `PartialEq`: um `BarState` igual não redesenha;
  cada `IconRef` vira `Handle` uma vez. Com o shell fora do ar, a barra desenha o último estado e os cliques
  esperam na fila.

- [ ] **Passo 1: testes que falham** (`shell_link.rs`)

```rust
fn a_left_click_launches_raises_or_previews_by_the_number_of_windows()
fn a_middle_click_always_opens_a_new_window()
fn a_right_click_asks_for_the_menu_with_the_items_own_data()   // menu_of: is_pinned, actions, exec, window_ids from the item
fn an_item_without_windows_has_no_hover()
// src/shared/guards/bar.rs
fn the_bar_applet_touches_no_disk_bus_or_compositor() {
    for src in [include_str!("../../bar/app.rs"), include_str!("../../bar/view.rs"), include_str!("../../bar/dnd.rs")] {
        for banned in ["std::fs::", "Config::new(", "Connection::session(", "connect_to_env(", "fde::Iter::new("] {
            assert!(!src.contains(banned), "{banned}");
        }
    }
}
```

- [ ] **Passo 2:** `TESTE bar` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +5 − 4 (`wayland_handler.rs`);
  os 5 testes de `compute_overflow_cutoffs`/`index_in_list` e os de `fx`, `zoomed`, `anim` continuam.

### Task 35: popups na lista única de janelas

**Onda:** 6C · **Depende de:** 28, 29, 33 · **Trabalhador:** sonnet high

**Files:** Modify: `src/bar/popups/host.rs`, `src/bar/popups/mod.rs`, `src/shared/guards/popups.rs`
· Delete: `src/bar/popups/wayland.rs`

**Interfaces:**
- `TaskbarPopups` deixa de ter worker Wayland: títulos de `state::get().windows`, ações por
  `state::get().win_cmds` (`ToggleWindow` → `windows::Cmd::Toggle`), capturas pelo `Scheduler`/`ThumbStore`
  compartilhados (`Part::thumb_changed` redesenha só o cartão daquela janela), fixar/desafixar por
  `pin_edits` (sai o `Config::new` de `host.rs:~800`). Contêineres e itens de menu passam a
  `design::{surface_box, menu_item}` (mesma aparência).

- [ ] **Passo 1:** acrescentar a `guards/popups.rs` (a tabela de estilo dessa área já é vazia):
  `the_popups_have_no_wayland_connection_of_their_own` (`!host.rs.contains("connect_to_env(")`, e o arquivo
  `wayland.rs` não é mais incluído). **Passo 2:** `TESTE shared::guards` → FALHA. **Passo 3:** implementar.
  **Passo 4:** `SUITE` +1; print antes/depois da prévia e do menu.

### Task 36: menu Iniciar: lista única, índice único, cartão único — FASE DE RISCO

**Onda:** 6C · **Depende de:** 28, 29, 33 · **Trabalhador:** sonnet high

**Files:** Modify: `src/start/mod.rs`, `src/start/menu.rs`, `src/start/menu/{application,load,preview_ui,
preview_card,open_glue,popup,drag_glue,uninstall_flow,launch}.rs`, e só o estilo de
`src/start/menu/{group_ui,pages,search,start_button,style,tiles,uninstall_ui}.rs`, `src/shared/guards/menu.rs`
· Delete: `src/start/menu/toplevels.rs`

**Interfaces:**
- Janelas e miniaturas vêm de `state::get()` (sai a thread própria, `WindowsReady`, `Command`, `capture_gate`,
  `thumbs` local); `Tool::ShowDesktop` vira `windows::Cmd::MinimizeAll`, e `cosmic-taskbar --show-desktop`
  (`start/mod.rs`) vira `ctl` com `AppletCmd::ShowDesktop` (tratado desde a Task 33). `reload_apps` passa a ler `state::get().apps` (o menu
  constrói seus `rasters` a partir do índice; sai o `fde::Iter` de `load.rs:145`). Fixados: leitura de
  `state::get().pinned.menu`, escrita por `pin_edits` (`save_pinned` sai). O contêiner da prévia de "Abertos"
  (`preview_card.rs:60-75`: raio 8, sombra própria) passa a `design::surface_box(Box::Popup)` — **a mudança de
  visual aprovada**. `STYLE_LITERALS` dos arquivos de `start/menu/` vai a 0.
- A máquina de hover do menu (`preview.rs`, pura, com seus testes) **fica**: a posição dentro do menu é dela.

- [ ] **Passo 1:** em `guards/menu.rs`: `the_menu_reads_windows_apps_and_pins_from_the_shell` (nenhum de
  `connect_to_env(`, `fde::Iter::new(`, `Config::new("com.system76.CosmicAppList"` em `src/start/menu/*.rs`) e as
  entradas de `start/menu/*` em `STYLE_LITERALS` a 0. **Passo 2:** → FALHA. **Passo 3:** implementar.
  **Passo 4:** `SUITE` +1 − os testes de `toplevels.rs` (listar); os de `preview/tests*.rs` continuam.

### Task 37: switcher na lista única

**Onda:** 6C · **Depende de:** 28, 29, 33 · **Trabalhador:** sonnet high

**Files:** Modify: `src/switcher/mod.rs`, `src/switcher/view.rs`, `src/switcher/icons.rs`,
`src/shared/guards/switcher.rs` · Delete: `src/switcher/wayland.rs`

**Interfaces:**
- `SwitcherApp` usa `state::get()` para janelas (`Part::windows_changed` atualiza `windows`/`window_order`/MRU),
  ações (`windows::Cmd::{Activate, Close}`), miniaturas (`ThumbStore`, `Scheduler`: sai `CAPTURE_ACTIVE`) e
  `state::get().apps` no lugar da varredura de `IconResolver::reload`. `STYLE_LITERALS` de `switcher/*` vai a 0
  (mesmos valores, agora tokens: o visual do switcher não muda).

- [ ] **Passo 1:** em `guards/switcher.rs`: `the_switcher_has_no_wayland_connection_of_its_own` e as entradas de
  `switcher/*` a 0. **Passo 2:** → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1 (os 5 testes do
  guardião já mudaram de casa na Task 27; os 8 de `state.rs` e os 3 de `service.rs` continuam).

### Task 38: Canto sem conexão Wayland própria

**Onda:** 6C · **Depende de:** 28 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/show_desktop.rs`, `src/central/workspaces.rs`, `src/central/privileged.rs`,
`src/central/mod.rs`, `src/shared/guards/corner.rs`

**Interfaces:**
- O botão "mostrar desktop" (applet e parte do Canto) manda `AppletCmd::ShowDesktop` (sai a thread de
  `show_desktop.rs:208`); o tiling da área ativa (`workspaces.rs`, usado pelo Central hospedado) lê
  `state::get().windows` (`Snapshot.tiling`) e pede por `windows::Cmd::SetTiling(bool)` (os dois existem desde a
  Task 27; sai a thread de `workspaces.rs:44`). `privileged::take()` deixa de ser chamado nos applets.

- [ ] **Passo 1:** em `guards/corner.rs`: `the_corner_opens_no_wayland_connection` (`show_desktop.rs` e `workspaces.rs`
  sem `privileged::connection(` nem `connect_to_env(`). **Passo 2:** → FALHA. **Passo 3:** implementar.
  **Passo 4:** `SUITE` +1 − os testes apagados com as threads (listar).

### Task 39: superfícies do Central nos tokens

**Onda:** 6C · **Depende de:** 29 · **Trabalhador:** sonnet high

**Files:** Modify (só estilo): `src/central/{app,calendar,pages,widgets}.rs`,
`src/central/monitor/{chart,dots,panels}.rs`, `src/central/notifications/{config,toast}.rs`,
`src/shared/guards/central.rs`

**Interfaces:**
- Cada literal de raio, sombra e cor desses arquivos passa a usar o token de `design::tokens` do seu papel (criados
  na Task 29 com **o mesmo valor**: ex. `TILE_RADIUS`, `TOAST_RADIUS`, `toast_shadow()`); dois papéis com o mesmo
  valor só compartilham token se forem a mesma coisa na tela. As entradas desses arquivos em `STYLE_LITERALS` vão a 0.
  Ficam com a contagem congelada, como exceção escrita na tabela: `monitor/weather/{scene,view}.rs` (as cores são
  a ilustração do clima, não estilo de superfície) e `tray/components/view.rs` (apagado na Task 51).
  Nenhum componente novo: só tokens (o visual do Central não muda).

- [ ] **Passo 1:** zerar as entradas em `STYLE_LITERALS`. **Passo 2:** `TESTE shared::guards` → FALHA.
  **Passo 3:** converter. **Passo 4:** `SUITE` (contagem igual); prints antes/depois do Central, do Monitor, de um
  toast e do histórico do clipboard, lado a lado, sem diferença.

### Task 40: sem redesenho à toa

**Onda:** 6D · **Depende de:** 34–39 · **Trabalhador:** sonnet high

**Files:** Modify: `src/bar/popups/host.rs`, `src/start/menu/application.rs`, `src/start/menu/tiles.rs`,
`src/switcher/mod.rs`, `src/switcher/view.rs`, `src/central/panels/mod.rs`, `src/shell/app.rs`,
`src/shell/mod.rs`, `src/shared/mod.rs`, `src/shared/guards/mod.rs`, `src/central/clipboard/mod.rs` (só `mod reduce;`)
· Create (esqueletos vazios da Onda 7, com as linhas `mod`): `src/shared/{cache_cap,debounce,ratelimit}.rs`,
`src/shell/{janitor,wl_health}.rs`, `src/central/clipboard/reduce.rs`, `src/shared/guards/ui_io.rs`

**Interfaces:**
- Produz, em cada parte e no `Shell`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Timer { Animation, PreviewRefresh, ToastExpiry, Clock, Watchdog }
/// The periodic wake-ups this part needs right now; `subscription()` builds its time subscriptions from
/// this list and from nothing else.
pub fn timers(&self) -> Vec<Timer>;
```

- Regras: sem superfície mapeada, `timers()` de uma parte é vazio; o único despertar do `Shell` parado é
  `Timer::Watchdog` (10 s, não desenha). Listas longas (grade de apps do menu, cartões da prévia, grade do
  switcher) usam `iced::widget::lazy` com chave no dado imutável do item (a feature `lazy` já vem ligada na
  libcosmic); um `Thumb` novo redesenha só o seu cartão.

- [ ] **Passo 1: testes que falham** (um por parte, montando o estado mínimo por um construtor de teste
  `fn idle_for_test() -> Self` sem I/O)

```rust
fn with_nothing_shown_the_popups_ask_for_no_timer()      // TaskbarPopups::idle_for_test().timers().is_empty()
fn with_nothing_shown_the_menu_asks_for_no_timer()
fn with_nothing_shown_the_switcher_asks_for_no_timer()
fn with_nothing_shown_the_panels_ask_for_no_timer()      // no toast, no OSD, no panel
fn a_toast_on_screen_is_the_only_reason_the_panels_tick()
fn the_idle_shell_only_beats_for_the_watchdog()          // Shell timers == [Timer::Watchdog]
```

- [ ] **Passo 2:** `TESTE timers` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +6.

**Conferência da Onda 6 (Diretor):** `pgrep -fa cosmic-taskbar` = 1 shell + applets; parado 60 s: `top -b -n 3 -d 20
-p <pids>` mostra 0,0 % em todos; `scripts/measure.sh <pid>` do shell e de cada applet somados < 250 MB de PSS;
fixar/desafixar na barra e no menu; arrastar para reordenar; prévia de "Abertos" no menu com o contêiner novo.

---

## Onda 7 — tetos, escrita agrupada, logs, UI sem I/O

### Task 41: tetos de cache e zelador

**Onda:** 7A · **Depende de:** 40 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shared/cache_cap.rs`, `src/shell/janitor.rs`, `src/shell/services.rs`

**Interfaces:**
- Produz:

```rust
// src/shared/cache_cap.rs
pub struct Entry { pub path: PathBuf, pub bytes: u64, pub modified: SystemTime }
/// What to delete so the directory fits `max_bytes` and holds nothing older than `max_age`: the old
/// ones, then the least recently modified until it fits. Pure.
pub fn plan(entries: &[Entry], max_bytes: u64, max_age: Duration, now: SystemTime) -> Vec<PathBuf>;
pub fn enforce(dir: &Path, max_bytes: u64, max_age: Duration) -> std::io::Result<(usize, u64)>;   // (files, bytes) removed
// src/shell/janitor.rs
pub const COVERS_MAX_BYTES: u64 = 16 * 1024 * 1024;  pub const COVERS_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
pub const EVERY: Duration = Duration::from_secs(6 * 3600);
/// Supervised service "janitor": at start and every EVERY — the covers' cache
/// (~/.cache/io.github.Aenes0.CosmicCentral/covers), the icons' (ICONS_MAX_BYTES) and the tray's pixmaps.
pub fn service(stop: Stop) -> Result<(), String>;
```

- [ ] **Passo 1: testes que falham:** `old_files_go_whatever_the_size`, `the_least_recent_go_until_it_fits`,
  `a_directory_within_its_limits_loses_nothing`, `an_empty_or_missing_directory_is_fine`,
  `enforce_removes_what_the_plan_says` (diretório temporário com 5 arquivos).
- [ ] **Passo 2:** `TESTE cache_cap` → FALHA. **Passo 3:** implementar. **Passo 4:** → 5 passed; `SUITE` +5.

### Task 42: clipboard: formatos com teto e imagens reduzidas

**Onda:** 7A · **Depende de:** 40 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/clipboard/reduce.rs`, `src/central/clipboard/keep.rs`,
`src/central/clipboard/service.rs`

**Interfaces:**
- Produz:

```rust
// keep.rs
/// The formats read from a copy: the history's (TEXT_TYPES, image/png) and the ones offered again when
/// the source leaves — "text/html", "text/uri-list", "x-special/gnome-copied-files". Nothing else.
pub const KEPT_TYPES: &[&str];
pub fn readable(types: &[String]) -> Vec<String>;            // now: the offered ones that are in KEPT_TYPES (still no META_TYPES, no marks)
// Limits::default(): per_format 8 MiB, total 16 MiB, idle 2 s      (were 16 MiB and 32 MiB)
// reduce.rs
pub const IMAGE_MAX_SIDE: u32 = 2048;  pub const IMAGE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// A PNG to keep: as it came when within both limits; else scaled down (never up) to fit the side,
/// then re-encoded; `None` when it is not an image the `image` crate reads.
pub fn image(png: &[u8]) -> Option<Vec<u8>>;
```

- `service.rs`: a redução e a miniatura rodam na thread de leitura (`:551`), nunca na do laço Wayland.

- [ ] **Passo 1: testes que falham:** `only_the_formats_the_history_or_a_re_offer_uses_are_read` (oferta com
  `application/x-qt-image`, `text/html`, `UTF8_STRING`, `SAVE_TARGETS` → só `text/html` e `UTF8_STRING`);
  `a_small_image_is_kept_as_it_came`; `a_huge_image_is_scaled_down_to_the_side` (4096×1024 → 2048×512);
  `what_is_not_an_image_is_refused`; `the_limits_are_eight_and_sixteen_megabytes`.
- [ ] **Passo 2:** `TESTE central::clipboard` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +5.

### Task 43: escrita agrupada e estado em memória

**Onda:** 7A · **Depende de:** 22, 40 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shared/debounce.rs`, `src/central/clipboard/mod.rs`, `src/central/notifications/mod.rs`

**Interfaces:**
- Produz:

```rust
// src/shared/debounce.rs
pub const QUIET: Duration = Duration::from_millis(500);  pub const AT_MOST: Duration = Duration::from_secs(5);
/// When a value changed at `changed` (first unsaved change at `first`) is due on disk: QUIET after the
/// last change, never later than AT_MOST after the first.
pub fn due(first: Instant, changed: Instant) -> Instant;
/// The value in memory is the truth; `set` never touches the disk. One writer thread saves the newest
/// value when `due` (tmp + rename), and `flush` saves at once (on stop).
pub struct Debounced<T> { … }
impl<T: Clone + Send + 'static> Debounced<T> {
    pub fn new(initial: T, save: impl Fn(&T) -> std::io::Result<()> + Send + 'static) -> Self;
    pub fn get(&self) -> T;  pub fn set(&self, value: T);  pub fn flush(&self);  pub fn writes(&self) -> u64;
}                                              // Drop flushes: a service that stops loses nothing
// clipboard/mod.rs: pub const DISK_MAX_BYTES: u64 = 32 * 1024 * 1024; pub const PINNED_MAX: usize = 50;
// notifications/mod.rs: pub const BODY_MAX_CHARS: usize = 2000;
```

- `Store::change`/`update` deixam de reler o arquivo a cada mudança: leem uma vez na partida (com o tratamento
  `.json.bad` de hoje), mudam o valor em memória e passam a `Debounced`; `load()` de quem está no shell lê a
  memória. Poda do clipboard: além de `KEEP = 15` não fixados, no máximo `PINNED_MAX` fixados e
  `DISK_MAX_BYTES` de imagens (as não fixadas mais antigas saem primeiro). O corpo de uma notificação é cortado em
  `BODY_MAX_CHARS` ao entrar na lista. As assinaturas públicas de `Store` não mudam (os serviços não são tocados).

- [ ] **Passo 1: testes que falham:** `a_burst_of_changes_is_one_write` (100 `set` em 50 ms → `writes() == 1`
  depois de 700 ms, e o arquivo tem o último valor); `a_steady_stream_still_reaches_the_disk`
  (`due(first, first + 10 s) == first + AT_MOST`); `flush_saves_now`; `set_does_not_read_the_disk` (apagar o
  arquivo entre `set`s não muda `get()`); `pinned_entries_past_the_cap_are_refused` ;
  `images_past_the_disk_cap_drop_the_oldest_unpinned`; `a_long_body_is_cut_at_the_cap_on_a_char_boundary`.
- [ ] **Passo 2:** `TESTE debounce` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +7.

### Task 44: logs com limite de taxa e saúde da conexão Wayland

**Onda:** 7A · **Depende de:** 27, 40 · **Trabalhador:** sonnet high

**Files:** Modify: `src/shared/ratelimit.rs`, `src/shell/wl_health.rs`, `src/shared/logging.rs`,
`src/shell/windows.rs`

**Interfaces:**
- Produz:

```rust
// src/shared/ratelimit.rs
pub const PER_MINUTE: u32 = 10;
pub enum Verdict { Pass, PassWithSuppressed(u32), Drop }
/// Per (target, message): the first PER_MINUTE in a minute pass; the rest are dropped; the first one of
/// the next minute passes carrying how many were dropped.
pub struct Limiter { … }
impl Limiter { pub fn check(&mut self, key: u64, now: Instant) -> Verdict; }
/// A `tracing_subscriber` filter layer over `Limiter`; `logging::init` installs it for every mode.
pub struct RateLimit;
// src/shell/wl_health.rs
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(10);
/// The compositor is gone when the windows' service could not connect for GIVE_UP_AFTER in a row.
pub fn gone(first_failure: Option<Instant>, now: Instant) -> bool;
/// Called by the windows' service on each failed and each good connection; when `gone`, logs once and
/// ends the process with code 1 (systemd restarts it; with no session, the unit stops with the session).
pub fn report(connected: bool);
```

- [ ] **Passo 1: testes que falham:** `the_eleventh_line_in_a_minute_is_dropped`;
  `the_next_minute_says_how_many_were_dropped` (`PassWithSuppressed(5)`); `different_messages_do_not_share_a_budget`;
  `a_thousand_identical_errors_log_ten_lines` (pelo contador de `shared/logging.rs` de teste);
  `ten_seconds_without_a_compositor_is_gone_and_one_good_connection_resets_it`.
- [ ] **Passo 2:** `TESTE ratelimit` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +5.

### Task 45: notificações: imagens de toast em miniatura

**Onda:** 7A · **Depende de:** 20 · **Trabalhador:** sonnet medium

**Files:** Modify: `src/central/notifications/toast.rs`, `src/central/notifications/service.rs`

**Interfaces:**
- Produz: `pub const TOAST_IMAGE_SIDE: u32 = 96;` e `pub fn thumbnail(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)>`
  em `toast.rs` (RGBA com o lado maior ≤ 96, nunca ampliado; `None` se não for imagem). A imagem de um toast é
  reduzida em `spawn_blocking` quando a notificação chega (em `service.rs`), e a view só usa a miniatura. A thread
  de `wait` do som (`service.rs:256`) passa a `shared::spawn::reap`.

- [ ] **Passo 1: testes que falham:** `a_large_image_becomes_a_thumbnail` (1024×512 → 96×48);
  `a_small_image_is_not_enlarged`; `garbage_is_not_an_image`.
- [ ] **Passo 2:** `TESTE notifications::toast` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +3.

### Task 46: thread de UI sem I/O

**Onda:** 7B · **Depende de:** 36, 40, 43 · **Trabalhador:** sonnet high

**Files:** Modify: `src/central/tiles.rs`, `src/central/services.rs`, `src/central/media.rs`,
`src/central/monitor/mod.rs`, `src/central/monitor/config.rs`, `src/central/app.rs`, `src/central/host.rs`,
`src/central/panels/service.rs`, `src/start/menu/{application,load,launch,resize_glue}.rs`, `src/start/menu.rs`,
`src/shared/guards/ui_io.rs`

**Interfaces:**
- Câmera: `services::camera_installed()` (`services.rs:2313`) deixa de varrer `/sys` na chamada: lê um
  `AtomicBool` atualizado pelo serviço de áudio/câmera que já existe (`audio.rs:366`, inotify) e uma vez na
  partida; `Tile::available()` (`tiles.rs:107`) fica barato sempre.
- D-Bus: as 11 aberturas de conexão de `services.rs` (`:199, :668, :724, :740, :750, :823, :846, :1166, :1213,
  :1246, :1999`) e as de `media.rs` (`:267, :332, :342`) usam `shell::dbus::{session, system}`.
- Monitor: `monitor::config::modified()` (varredura de diretório em `settings_tick`, `mod.rs:340`) sai; fica só o
  `Config::watch` que já existe (`mod.rs:780`).
- Menu: `config().set(..)` em `update` (`application.rs:388`, `launch.rs:~96`, `resize_glue.rs:~9`) vai para um
  `Debounced` de configuração do menu; `panel_on_top()` (`load.rs:330`, lido em `show()`) é lido uma vez e
  atualizado por watch.
- Processos: os `std::process::Command`/`host::spawn` de `central/app.rs` (`:1618, :1638, :2262, :2448,
  :2655-2685`) e as threads de `wait` (`host.rs:48`, `app.rs:1657`, `panels/service.rs:208`) passam a
  `shared::spawn::{command, reap}`.

- [ ] **Passo 1: teste que falha** (`guards/ui_io.rs`)

```rust
fn ui_code_does_no_blocking_io() {
    // (file, banned substrings) — none may appear:
    // central/tiles.rs: "std::fs::", "read_dir("          central/monitor/mod.rs: "config::modified("
    // central/services.rs, central/media.rs: "Connection::session(", "Connection::system("
    // start/menu/application.rs, start/menu/launch.rs, start/menu/resize_glue.rs: "Config::new(", ".set(\""
    // central/app.rs, central/host.rs: "thread::spawn(", "Command::new("
}
```

- [ ] **Passo 2:** `TESTE shared::guards` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +1.

---

## Onda 8 — auto-medição

### Task 47: o shell mede a si mesmo e às interações

**Onda:** 8 · **Depende de:** 46 · **Trabalhador:** sonnet high

**Files:** Create: `src/shell/selfmeasure.rs`, `src/shell/latency.rs` · Modify: `src/shell/mod.rs`,
`src/shell/services.rs`, `src/shell/app.rs`, `src/shell/ctl.rs`, `src/shell/proto.rs`

**Interfaces:**
- Produz:

```rust
// src/shell/selfmeasure.rs
pub const EVERY: Duration = Duration::from_secs(15 * 60);
pub fn parse_pss_kb(smaps_rollup: &str) -> Option<u64>;            // the "Pss:" line
pub fn parse_threads(status: &str) -> Option<u32>;                 // the "Threads:" line
#[derive(Debug, PartialEq)] pub struct Sample { pub pss_kb: u64, pub fds: u32, pub threads: u32 }
pub fn sample(pid: u32) -> Option<Sample>;                         // /proc/<pid>/{smaps_rollup,status,fd}
pub fn compositor_pid() -> Option<u32>;                            // the process named "cosmic-comp" of this user
/// "medicao shell_pss_kb=… shell_fds=… shell_threads=… comp_pss_kb=… comp_fds=… comp_threads=… perdidos=… reinicios=…"
/// (the comp_ fields are "-" when cosmic-comp was not found).
pub fn line(shell: &Sample, comp: Option<&Sample>, lost: u64, restarts: u32) -> String;
pub fn service(stop: Stop) -> Result<(), String>;                  // supervised "selfmeasure": one line at start and every EVERY
// src/shell/latency.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)] pub enum Interaction { Preview, Menu, Start, Click }
pub const KEEP: usize = 512;                                       // per interaction, newest
#[derive(Default)] pub struct Recorder { … }
impl Recorder { pub fn record(&mut self, what: Interaction, took: Duration); pub fn p95(&self, what: Interaction) -> Option<Duration>;
                pub fn count(&self, what: Interaction) -> usize; pub fn report(&self, lost: u64) -> String; }
// proto.rs: AppletCmd::Latencies; ShellEvent::Report(String).  ctl verb "latencias" prints it.
```

- Carimbos: o início é `Frame.sent_us` do comando (para `Preview`, somado a `HOVER_OPEN`: a meta conta além do
  atraso); o fim é o primeiro `Mapped`/`Reveal` da superfície (`Preview`, `Menu`, `Start`) ou o `Snapshot` em que
  a janela pedida vira `active` (`Click`). Formato de `report`: uma linha por interação,
  `<nome> n=<n> p95_ms=<x>`, e `perdidos=<n>`.

- [ ] **Passo 1: testes que falham:** `the_pss_line_is_found` ("Rss: 10 kB\nPss: 1234 kB\n" → 1234);
  `a_file_without_it_is_none`; `the_line_has_every_field_and_dashes_without_compositor`;
  `p95_of_one_to_a_hundred_ms_is_ninety_five`; `only_the_newest_are_kept` (600 registros → `count == 512`);
  `no_samples_no_p95`; `the_report_names_each_interaction_and_the_lost_count`.
- [ ] **Passo 2:** `TESTE shell::selfmeasure` e `shell::latency` → FALHA. **Passo 3:** implementar.
  **Passo 4:** `SUITE` +7.

---

## Onda 9 — carga com as metas

### Task 48: simulação de interações e script das metas

**Onda:** 9 · **Depende de:** 47, 7 · **Trabalhador:** sonnet high

**Files:** Create: `scripts/medir-latencia.sh` · Modify: `src/shell/proto.rs`, `src/shell/ctl.rs`, `src/shell/app.rs`,
`tests/carga.sh`

**Interfaces:**
- Produz:

```rust
// proto.rs
pub enum Simulated { Preview { output: String }, Menu { output: String }, Start, Click { output: String } }
AppletCmd::Simulate(Simulated)        // only from Client::Ctl
// app.rs: pure
/// The app a simulation acts on: the first item of that output's bar with at least one window (two for
/// Click, so that raising the other one is a real change); None when there is none.
pub fn simulation_target(bar: &feed::taskbar::BarState, need_windows: usize) -> Option<&feed::taskbar::BarItem>;
/// Whether the measured p95s meet the spec: Preview <= 150 ms, Menu <= 100 ms, Start <= 120 ms,
/// Click <= 100 ms, lost == 0. Returns the misses, by name.
pub fn misses(preview: Option<Duration>, menu: Option<Duration>, start: Option<Duration>, click: Option<Duration>, lost: u64) -> Vec<&'static str>;
// ctl verbs: "simular <previa|menu|iniciar|clique> [saída]" and "metas" (prints the report; exit 1 when `misses` is not empty)
```

- `Simulate` injeta o mesmo `PopupCmd`/`StartAction`/`WindowAction` que o applet mandaria e fecha o que abriu
  depois de medido. `scripts/medir-latencia.sh [--carga]`: recusa-se com jogo aberto; com `--carga` liga
  `scripts/carga.sh start`; para cada saída (`cosmic-randr list`), 100× cada `simular`, com 300 ms entre elas; ao
  fim `cosmic-taskbar ctl metas`, desliga a carga e sai com o código do `metas`. Limite declarado no cabeçalho do
  script: mede do comando do applet em diante (o caminho do ponteiro até o applet confere-se à mão; o host não
  tem injeção de entrada).

- [ ] **Passo 1: testes que falham:** `every_goal_met_is_no_miss`; `each_goal_over_its_limit_is_named`
  (`misses(Some(151 ms), Some(100 ms), Some(121 ms), Some(100 ms), 0) == ["previa", "iniciar"]`);
  `a_single_lost_command_is_a_miss`; `an_interaction_never_measured_is_a_miss`;
  `the_simulation_picks_an_app_with_enough_windows`; e em `tests/carga.sh`: `medir-latencia.sh` recusa-se com o
  `pgrep` falso do jogo.
- [ ] **Passo 2:** `TESTE shell::app` → FALHA. **Passo 3:** implementar. **Passo 4:** `SUITE` +5; `sh tests/carga.sh`.

**Conferência da Onda 9 (Diretor, jogo fechado, OK):** `scripts/medir-latencia.sh` e `scripts/medir-latencia.sh
--carga` → sai 0; comparar com a saída de `medir-antes.sh` guardada na Onda 1. **Renderizador:** repetir com
`COSMIC_TASKBAR_SHELL_BACKEND=tiny-skia` (drop-in temporário `Environment=`), medir PSS (`ctl latencias` +
`scripts/measure.sh`), VRAM (`nvidia-smi --query-compute-apps=pid,used_memory --format=csv`) e as metas;
registrar o `Ruling` com os números e fixar o escolhido em `shell::backend`. Meta não atingida → abrir correção
com o controlador da frente antes de seguir (a opção de manter a superfície da prévia mapeada com `input_zone`
vazio fica registrada como caminho, Divergência 9).

---

## Onda 10 — instalação final, atalhos, limpeza

### Task 49: instalação, unidades e atalhos

**Onda:** 10 · **Depende de:** 48 · **Trabalhador:** sonnet high

**Files:** Modify: `install.sh`, `setup.sh`, `config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom`,
`extras/bin/cosmic-taskbar-update` (se reinicia unidades antigas), `tests/shell_units.sh`

**Interfaces:**
- `install.sh`: `cargo build --release --locked`; texto do cabeçalho descreve o shell; remove de `$units`, de
  `~/.config/systemd/user` e de `$dbus` o que sobrou das unidades antigas (`central-*`, `cosmic-switcher`,
  `logi-osd`) com `disable --now` antes; mata residentes antigos (`pkill -f "cosmic-taskbar --(menu|tools|taskbar-popups)$"`,
  uma última vez); mantém os links `cosmic-ext-applet-{taskbar,start,central}` e `logi-osd`; ao fim, se a versão
  do protocolo do binário instalado difere da do applet em execução (`cosmic-taskbar ctl ping` responde, mas os
  applets não reconectam em 3 s), chama `reiniciar-painel`.
- `setup.sh`: Super continua `"$bin --menu"` e Super+X `"$bin --tools"` (agora o cliente mínimo); as quatro
  ligações de Alt+Tab/Super+Tab com `busctl` são trocadas (sed idempotente) por
  `Spawn("$bin ctl switcher mostrar \"$COSMIC_ACTIVE_OUTPUT\"")` e `… voltar …`; `--undo` remove as novas.
  O arquivo `custom` do repositório recebe as mesmas quatro linhas e Super+X com `cosmic-taskbar --tools`.
- `tests/shell_units.sh`: acrescenta — depois de um `install.sh` com `prefix` temporário e `cargo` falso no
  `PATH` — que não existe nenhum `central-*.service`, `cosmic-switcher.service` nem `logi-osd.service` instalado, e
  que cada arquivo de `dbus-1/services` aponta `SystemdService=cosmic-taskbar-shell.service`.

- [ ] **Passo 1:** estender `tests/shell_units.sh` e criar em `tests/setup_shortcuts.sh` o caso: `custom` com as
  quatro linhas `busctl` → depois de `setup.sh` (com `HOME` temporário) tem quatro `ctl switcher` e nenhum
  `busctl`; rodar de novo não duplica. **Passo 2:** os dois scripts → FALHA. **Passo 3:** implementar.
  **Passo 4:** os dois → `ok`; `sh -n install.sh setup.sh`.

### Task 50: painel de controle: nomes de unidade

**Onda:** 10 · **Depende de:** 25 · **Trabalhador:** sonnet medium

**Files:** Modify: `src/control_panel/data.rs` (`:757-765, :1023-1027, :1047`), `src/control_panel/chrome.rs`
(`:103-107` e os testes `:197-216`), `src/control_panel/search_index.rs` (`:249-251`),
`src/control_panel/views/optional.rs` (`:39, :45`), `src/control_panel/views/osd.rs` (`:37, :48`),
`src/control_panel/views/security.rs` (`:177`)

**Interfaces:**
- As cinco unidades antigas viram uma: `("cosmic-taskbar-shell.service", "Shell da barra (prévia, menus, Central,
  Alt+Tab, avisos)", false)`; toda seção que dependia de uma delas (`Central`, `Monitor`, `Notifications`,
  `DevicesOsd`, `Optional`) passa a depender dela; "reiniciar" de qualquer uma reinicia o shell; a detecção do
  switcher instalado (`data.rs:757-765`) passa a ser "o shell está instalado".

- [ ] **Passo 1:** reescrever os testes de `chrome.rs:197-216` para a unidade nova (uma seção com o shell parado
  acende o alerta; com ele ativo, não) e acrescentar `no_section_names_a_unit_that_no_longer_exists` (nenhum dos
  cinco nomes antigos em `src/control_panel/**`). **Passo 2:** `TESTE control_panel` → FALHA. **Passo 3:**
  implementar. **Passo 4:** `SUITE` +1.

### Task 51: limpeza

**Onda:** 10 · **Depende de:** 34–38 · **Trabalhador:** sonnet high

**Files:** Modify: `src/main.rs`, `src/bar/mod.rs`, `src/bar/popups/host.rs`, `src/central/mod.rs`,
`src/central/monitor/mod.rs`, `src/central/tray/mod.rs`, `src/shared/guards/central.rs` (sai a linha de
`tray/components/view.rs`), `Cargo.toml`, `gaps.md`
· Delete: `src/central/tray/components/{app,popups,drag,view}.rs` (o applet `--tray`, nunca instalado; fica
`status_menu.rs`, usado pelo Central), `third_party/libcosmic-patches/`, `scripts/libcosmic-patched.sh`, o bloco
`[patch]` comentado do tiny-skia no `Cargo.toml` (salvo `Ruling` da Onda 9 em contrário); em
`src/central/monitor/mod.rs`, os no-op `share_gpu` e `SHARE_GPU_EVERY`; em `src/bar/popups/host.rs`, o `run()` de aviso

**Interfaces:**
- `main.rs`: os modos que viraram parte (`--taskbar-popups`, `central --panels|--clipboard|--notifications|--tray`,
  `switcher`, `logi` sem flags) continuam reconhecidos, encaminham por `ctl` quando há o que encaminhar e saem 0
  com uma linha "agora é parte do shell"; o comentário do topo do arquivo descreve o shell. Os testes de `mode`
  são atualizados para isso.
- `gaps.md`: saem as entradas resolvidas (libcosmic sem `rev`, textos, cartão de prévia, serviço `--menu` vivo
  após instalar, arquivos grandes de `bar/app.rs`); entram as novas (limite da medição por simulação; o que a
  conferência ao vivo achou no arrastar da bandeja; decisões de `Ruling`).

- [ ] **Passo 1:** testes de `main.rs`: `the_parts_that_moved_into_the_shell_only_forward` (cada modo antigo →
  `Mode::Moved(_)`), mantendo os de `taskbar`, `start`, `workspaces`, `central` (applets), `control-panel`, `ctl`,
  `shell`. **Passo 2:** `TESTE tests` (de `main.rs`) → FALHA. **Passo 3:** implementar e apagar. **Passo 4:**
  `SUITE` → 0 falhas; relatório lista os testes removidos com os arquivos apagados (`popups.rs` da bandeja etc.).

### Task 52: verificação final (Diretor)

- [ ] `SUITE` e `BUILD` rodados pelo Diretor; contagem = 1119 + novos − removidos declarados, 0 falhas.
- [ ] Jogo fechado, OK do usuário: `./install.sh`; `pgrep -fa cosmic-taskbar` = 1 `shell` + applets (4 por
  monitor: `taskbar`, `start`, `central --corner`, `central --monitor`); nenhuma unidade antiga ativa.
- [ ] `scripts/medir-latencia.sh --carga` → 0; `cosmic-taskbar ctl metas` com `perdidos=0`.
- [ ] Parado: 0 % de CPU em todos os processos; PSS total < 250 MB.
- [ ] `kill -9` no shell com menu aberto: a barra fica; tudo volta em ≤ 1 s.
- [ ] Monitor: desligar/religar com o usuário.
- [ ] 8 h de uso: `journalctl --user -u cosmic-taskbar-shell | grep medicao` — PSS do shell cresce < 10 % depois
  da 1ª hora, fds e threads estáveis; nenhuma mensagem repetida > 10/min
  (`journalctl … --since -8h | sort | uniq -c | sort -n | tail`).
- [ ] Revisor (Fable) com a spec, este plano, o ledger e o Foco de revisão; G5 (vault, `gaps.md`).

---

## Cronograma paralelo

**Vale para a execução no lugar da seção "Ondas" e das linhas "Onda / Depende de" de cada task** (o conteúdo das
tasks não muda). 5 fases, até 6 frentes por fase; cada frente é uma fila de tasks num worktree próprio.

### Regras de execução

- **Worktrees:** 6 árvores destacadas, criadas uma vez (`git worktree add --detach ../cosmic-taskbar-f<N>`, sem
  branch, sem commit) e **reaproveitadas** em todas as fases (o `target/` de cada uma fica, e a recompilação é
  incremental). No começo de cada fase o Diretor iguala cada árvore ao checkout principal, incluindo o que não
  está commitado: `rsync -a --delete --exclude .git --exclude target <principal>/ <árvore>/`.
- **Compilação:** em cada árvore, `CARGO_TARGET_DIR=<árvore>/target` e `CARGO_BUILD_JOBS=5` (6 frentes × 5 = 30 dos
  32 núcleos). `FT <filtro>` = `flatpak-spawn --host sh -c 'cd <árvore> && CARGO_TARGET_DIR=<árvore>/target
  CARGO_BUILD_JOBS=5 cargo test --release <filtro> 2>&1 | tail -8'`. A regra do jogo fechado continua valendo.
- **Dono de arquivo:** uma frente só edita os arquivos da sua linha na tabela. Precisou de outro (inclusive
  `Cargo.toml`) → `STATUS: PERGUNTA` ao Diretor. Ninguém roda `cargo fmt` fora dos seus arquivos.
- **Junção ao fim da fase (Diretor):** (1) antes de aplicar qualquer coisa, para cada árvore,
  `diff -rq --exclude=.git --exclude=target <principal> <árvore>` só pode listar arquivos daquela frente; (2) copia
  para o principal os arquivos de cada frente e apaga os que ela declarou apagados; (3) `BUILD` e `SUITE` no
  principal, com a contagem esperada da fase; (4) só então abre a fase seguinte.
- **Esqueletos:** as criações de arquivo-esqueleto e de linhas `mod` pedidas nas Tasks 1, 8, 15, 16, 20, 25, 28 e
  40 já estão feitas pela junção J0: o trabalhador encontra o arquivo vazio e o preenche.
- **Linhas de registro em `services::start_all`** (uma por serviço) são da frente NÚCLEO da fase indicada.

### Dependência real × só de ordem

"Real" = precisa de símbolo ou arquivo que a outra task cria. "Ordem" = só mexe no mesmo arquivo (ou só faz
sentido em execução depois da outra).

| Task | Real | Só ordem/arquivo |
|---|---|---|
| 1 | — | — |
| 2 | — | — |
| 3 | 2 | — |
| 4, 5, 6, 7 | — | 7 usa `ctl ping` (9) só ao rodar |
| 8 | 2, 3, 5, 13 | 1 (`shell/app.rs`) |
| 9 | 2, 4, 5 | 1 (`main.rs`), 6 (arquivos lidos pelo `install.sh`) |
| 10, 11, 12, 13 | — | — |
| 14 | 2, 8, 10, 11, 12, 13 | 8 (`shell/app.rs`), 11 (`popups/wayland.rs`) |
| 15 | 2, 8 | 14 só em execução |
| 16 | 2, 8, 9, 10, 12, 13 | 14 (`shell/app.rs`); a remoção em `bar/popups/proto.rs`: 14 e 15 |
| 17, 18, 24 | 4 | — |
| 19 | 2, 10, 12, `shell/dbus.rs` (16a) | — |
| 20 | 4, 9, 17, 18, 19 | 16 (`shell/app.rs`, `ctl.rs`, `guards/mod.rs`), 9 (`install.sh`) |
| 21 | 8, 20 (`Services`) | — |
| 22 | 8, 19 (`Panels::tray`), 20 | 12 (`corner.rs`), 19 (`panels/mod.rs`), 39 (`central/app.rs`) |
| 23 | 2, 12, 16a | 1 (`switcher/service.rs`) |
| 25 | 2, 9, 20, 23, 24 | 20 (`shell/app.rs`, `services.rs`, `ctl.rs`, `main.rs`, `install.sh`) |
| 26 | — | — |
| 27 | 4, 11, 26 | 11 (`switcher/wayland.rs`) |
| 28 | 11, 12, 20 (`services.rs`), 26, 27 | 25 (`shell/app.rs`) |
| 29, 30 | — | — |
| 31, 32 | 4 | — |
| 33 | 13, 27, 28, 31, 32 | 15 (`bar/mod.rs`, `bar/app.rs`), 28 (`shell/app.rs`, `state.rs`) |
| 34 | 2, 8, 31, 33a | 15 (`bar/*`), 11; 33b só em execução |
| 35 | 28a, 29, 33b1 | 14 (`host.rs`), 11 |
| 36 | 9, 28a, 29, 31, 32, 33b1 | 16 (`start/*`), 11 |
| 37 | 28a, 29, 31, 33b1 | 23, 27 (`switcher/*`) |
| 38 | 8, 27, 28a | 20, 25 (`central/mod.rs`); 33b só em execução |
| 39 | 29 | 45 (`toast.rs`); antes de 22 e 46 em `central/app.rs` |
| 40 | — (o enum `Timer`, 40-0) | 22, 33, 35, 36, 37 (mesmos arquivos) |
| 41 | 4, 31 (`ICONS_MAX_BYTES`), 20 (registro) | — |
| 42 | — | 17 (`clipboard/service.rs`) |
| 43 | — | — |
| 44 | 27 | 27 (`shell/windows.rs`) |
| 45 | 13 | 18 (`notifications/service.rs`) |
| 46 | 13, 16a, 43 | 19, 21, 22, 36, 39, 40 (mesmos arquivos) |
| 47 | 2, 8, 9, 20 | 33, 40 (`shell/app.rs`) |
| 48 | 7, 9, 33a, 47 | 47 (`shell/app.rs`, `ctl.rs`, `proto.rs`) |
| 49 | 9, 25 (verbos `ctl switcher`) | 25 (`install.sh`) |
| 50 | — | 25 (as unidades antigas só somem com ela) |
| 51 | — | 14, 21, 22, 34–38, 40 |

### Tasks divididas (o brief de cada parte é o corte literal dos itens citados)

| Parte | O que leva da task |
|---|---|
| **16a** | Só `src/shell/dbus.rs` (o bloco "src/shell/dbus.rs" de Interfaces). |
| **16b** | Todo o resto da Task 16, **menos** a remoção em `src/bar/popups/proto.rs`. |
| **16c** | A remoção em `src/bar/popups/proto.rs` (`PopupCommand`, `socket_path`, `send_command`, `resolve_exe`, `spawn_host`, teste `popup_command_roundtrips_json`). |
| **20c** | De Task 20: em `central/panels/mod.rs`, saem `panels::run` e o `exit` de `Message::Quit`; o teste `the_panels_never_end_the_process`. |
| **25a** | Task 25 **menos** `src/switcher/mod.rs` e a guarda `the_switcher_never_ends_the_process`. |
| **25c** | De Task 25: em `switcher/mod.rs`, saem `run` e o `exit` de `DbusEvent::Quit`; a guarda. |
| **28a** | `src/shell/state.rs` (`Shared`, `init`, `get`, `outputs_diff` e os 3 testes) e os dois métodos novos de `Part` em `src/shell/part.rs`. |
| **28b** | O resto da Task 28: `Msg::Windows`/`Msg::Thumb` e o mapa em `shell/app.rs`, o registro `"windows"`. |
| **33a** | `src/shell/feed/taskbar.rs` (tipos, `Ids`, `Filter`, `build`, os 10 testes) e a mudança de `bar/launcher_entry.rs` para `src/shell/badges.rs`. |
| **33b1** | Os três campos novos de `state::Shared` (`apps`, `pinned`, `pin_edits`). |
| **33b2** | O resto da Task 33: publicação por conexão e os comandos `Window`/`Launch`/`Pin`/`ShowDesktop` em `shell/app.rs`; registros `"apps"`, `"pinned"`, `"badges"`, `"gpus"`. |
| **40-0** | O `enum Timer` do bloco de Interfaces da Task 40, uma vez, em `src/shell/part.rs` (as partes usam `crate::shell::part::Timer`). |
| **40a / 40b / 40c / 40d / 40e** | `timers()`, `idle_for_test()`, `lazy` e o(s) teste(s) de: popups (`host.rs`) / menu (`application.rs`, `tiles.rs`) / switcher (`mod.rs`, `view.rs`) / painéis (`panels/mod.rs`, 2 testes) / `Shell` (`shell/app.rs`). |
| **41a** | `shared/cache_cap.rs` e `shell/janitor.rs` com os 5 testes. **41b** = a linha de registro `"janitor"`. |
| **47a** | `shell/selfmeasure.rs` e `shell/latency.rs` com os 7 testes. **47b** = `AppletCmd::Latencies`, `ShellEvent::Report`, verbo `latencias`, carimbos em `shell/app.rs`, registro `"selfmeasure"`. |
| **51-m** | De Task 51: em `central/monitor/mod.rs`, saem os no-op `share_gpu` e `SHARE_GPU_EVERY`. |

### J0 — junção do Diretor, antes da Fase 1

Só arquivos vazios e linhas `mod` (nenhuma lógica); depois `SUITE` no principal (contagem igual à deixada pela Task 0).

- `src/main.rs`: `mod shell;`
- `src/shell/mod.rs` com `pub(crate) mod` para: `activation, app, apps, badges, capture, client, ctl, dbus, feed,
  guardian, icons, janitor, latency, outputs, part, pinned, proto, queue, selfmeasure, server, services, state,
  supervisor, surfaces, windows, wl_health` — e um arquivo vazio para cada um.
- `src/shell/feed/mod.rs`: `pub(crate) mod central; pub(crate) mod sensors; pub(crate) mod taskbar;` + os três arquivos.
- `src/shared/mod.rs`: `pub mod cache_cap; pub mod debounce; pub mod design; pub mod ratelimit; pub mod sd_notify;
  pub mod spawn; pub mod texts; #[cfg(test)] mod guards;` + arquivos vazios (`design/mod.rs`, `guards/mod.rs`).
- `src/shared/guards/mod.rs`: `mod bar; mod central; mod corner; mod menu; mod popups; mod switcher; mod ui_io;` + os sete arquivos.
- `src/central/clipboard/mod.rs`: `mod reduce;` + `reduce.rs`. `src/bar/mod.rs`: `mod shell_link;` + `shell_link.rs`.

### Fase 1 — fundações (nenhuma depende de outra task)

| Frente | Tasks, em ordem | Arquivos de que é dona | Verificação |
|---|---|---|---|
| 1-A NÚCLEO | 1 → 6 | `Cargo.toml`, `src/main.rs`, `src/shell/mod.rs`, `src/shell/app.rs`, `src/shared/sd_notify.rs`, `src/central/panels/watchdog.rs`, `src/switcher/service.rs`, `data/shell/*`, `tests/shell_units.sh` | `FT shell`, `FT sd_notify`, `tests/shell_units.sh` |
| 1-B | 2 → 3 → 30 | `src/shell/proto.rs`, `src/shell/queue.rs`, `src/shared/texts.rs`, `src/bar/texts.rs`, `src/start/texts.rs` | `FT shell::proto`, `FT shell::queue`, `FT texts` |
| 1-C | 4 → 5 → 7 | `src/shell/supervisor.rs`, `src/shell/activation.rs`, `scripts/{carga,prioridade,medir-antes}.sh`, `tests/carga.sh` | `FT shell::supervisor`, `FT shell::activation`, `sh tests/carga.sh` |
| 1-D | 10 → 12 → 16a | `src/shell/surfaces.rs`, `src/shell/part.rs`, `src/central/corner.rs`, `src/shell/dbus.rs` | `FT shell::surfaces`, `FT shell::part` |
| 1-E | 11 → 26 | `src/shell/capture.rs`, `src/shared/capture/worker.rs`, `src/bar/popups/wayland.rs`, `src/bar/wayland_handler.rs`, `src/start/menu/toplevels.rs`, `src/switcher/wayland.rs`, `src/shell/outputs.rs` | `FT capture`, `FT shell::outputs` |
| 1-F | 13 → 29 | `src/shared/spawn.rs`, `src/shared/design/*`, `src/shared/tokens.rs`, `src/shared/preview_card.rs`, `src/shared/guards/{mod,bar,popups,menu,switcher,corner,central}.rs` | `FT shared::spawn`, `FT shared::guards`, `FT preview_card` |

Junção: `SUITE` = anterior **+75**. Logo depois (jogo fechado, OK): `scripts/medir-antes.sh` na versão **instalada**
(antes de qualquer instalação nova). **Não instalar** ao fim desta fase (`panic = "unwind"` ainda sem o gancho).

### Fase 2 — conexão, serviços e partes

| Frente | Tasks, em ordem | Arquivos de que é dona | Verificação |
|---|---|---|---|
| 2-A NÚCLEO | 8 → 14 | `src/shell/server.rs`, `src/shell/client.rs`, `src/shell/app.rs`, `src/bar/popups/{host,mod,wayland}.rs` | `FT shell::server`, `FT shell::client`, `FT bar::popups` |
| 2-B | 9 → 32 → 31 | `src/shell/ctl.rs`, `src/main.rs`, `install.sh`, `src/shell/pinned.rs`, `src/shell/apps.rs`, `src/shell/icons.rs`, `src/start/menu/{icon_raster,load_icons}.rs` | `FT shell::ctl`, `FT shell::pinned`, `FT shell::apps`, `FT shell::icons`, `sh -n install.sh` |
| 2-C | 17 → 42 → 43 | `src/central/clipboard/{service,keep,reduce,mod}.rs`, `src/shared/debounce.rs`, `src/central/notifications/mod.rs` | `FT central::clipboard`, `FT debounce`, `FT central::notifications` |
| 2-D | 18 → 45 → 24 | `src/central/notifications/{service,toast}.rs`, `src/logi/**` | `FT central::notifications`, `FT logi` |
| 2-E | 19 → 23 → 47a | `src/central/panels/{mod,service}.rs`, `src/switcher/{mod,service}.rs`, `src/shell/selfmeasure.rs`, `src/shell/latency.rs` | `FT central::panels`, `FT switcher`, `FT shell::selfmeasure`, `FT shell::latency` |
| 2-F | 27 → 44 | `src/shell/windows.rs`, `src/shell/guardian.rs`, `src/switcher/wayland.rs`, `src/shared/ratelimit.rs`, `src/shared/logging.rs`, `src/shell/wl_health.rs` | `FT shell::windows`, `FT shell::guardian`, `FT ratelimit`, `FT wl_health` |

Junção: `SUITE` = anterior **+58**. **Não instalar** ao fim desta fase: os popups já estão no shell (14), mas o
applet ainda fala o protocolo antigo (15 é da Fase 3).

### Fase 3 — a barra passa a falar com o shell

| Frente | Tasks, em ordem | Arquivos de que é dona | Verificação |
|---|---|---|---|
| 3-A NÚCLEO | 16b → 20 (menos 20c) → 25a | `src/shell/app.rs`, `src/shell/ctl.rs`, `src/main.rs`, `install.sh`, `src/shell/services.rs`, `src/shell/feed/{mod,sensors,central}.rs`, `src/shared/guards/mod.rs`, `src/shared/overlay.rs`, `src/start/mod.rs`, `src/start/menu.rs`, `src/start/menu/{application,service,start_button,launch}.rs`, `src/start/tools.rs`, `src/central/mod.rs`, `data/central/*`, `data/switcher/*`, `data/logi/logi-osd.service` | `FT ctl`, `FT shell::services`, `FT shared::guards`, `sh -n install.sh`, `tests/shell_units.sh` |
| 3-B | 15 → 33a | `src/bar/app.rs`, `src/bar/mod.rs`, `src/bar/shell_link.rs`, `src/bar/launcher_entry.rs` (sai), `src/shell/badges.rs`, `src/shell/feed/taskbar.rs` | `FT bar::shell_link`, `FT feed::taskbar` |
| 3-C | 28a → 33b1 → 40-0 → 41a | `src/shell/state.rs`, `src/shell/part.rs`, `src/shared/cache_cap.rs`, `src/shell/janitor.rs` | `FT shell::state`, `FT cache_cap` |
| 3-D | 39 | `src/central/{app,calendar,pages,widgets}.rs`, `src/central/monitor/{chart,dots,panels}.rs`, `src/central/notifications/{config,toast}.rs`, `src/shared/guards/central.rs` | `FT shared::guards` |

Junção: `SUITE` = anterior **+26**. **Primeiro ponto de instalação** (jogo fechado, OK): fazer aqui as conferências
das Ondas 1, 2 e 4 e as de painéis/toasts/clipboard da Onda 3 (prioridade, `kill -9`, prévia, menus, Super, Central,
Alt+Tab, Logitech, prints antes/depois).

### Fase 4 — lista única, applets finos, sem redesenho à toa

| Frente | Tasks, em ordem | Arquivos de que é dona | Verificação |
|---|---|---|---|
| 4-A NÚCLEO | 28b → 33b2 → 40e (+ registros `"windows"`, `"apps"`, `"pinned"`, `"badges"`, `"gpus"`, `"janitor"`) | `src/shell/app.rs`, `src/shell/services.rs` | `FT shell::app`, `FT timers` |
| 4-B | 34 | `src/bar/{app,view,dnd,shell_link,mod,config}.rs`, `src/bar/wayland_handler.rs` e `src/bar/wayland_subscription.rs` (saem), `src/shared/guards/bar.rs` | `FT bar`, `FT shared::guards` |
| 4-C | 35 → 40a → 21 | `src/bar/popups/{host,mod}.rs`, `src/bar/popups/wayland.rs` (sai), `src/shared/guards/popups.rs`, `src/shell/feed/sensors.rs`, `src/central/monitor/{mod,sample}.rs`, `src/central/monitor/gpu_share.rs` (sai) | `FT shared::guards`, `FT timers`, `FT feed::sensors` |
| 4-D | 36 → 40b | `src/start/mod.rs`, `src/start/menu.rs`, `src/start/menu/*` (`toplevels.rs` sai), `src/shared/guards/menu.rs` | `FT start`, `FT shared::guards`, `FT timers` |
| 4-E | 37 → 40c → 38 | `src/switcher/{mod,view,icons}.rs`, `src/switcher/wayland.rs` (sai), `src/shared/guards/{switcher,corner}.rs`, `src/central/{show_desktop,workspaces,privileged,mod}.rs` | `FT switcher`, `FT shared::guards`, `FT timers` |
| 4-F | 22 → 40d → 50 | `src/shell/feed/central.rs`, `src/central/{app,background,corner}.rs`, `src/central/panels/mod.rs`, `src/control_panel/**` | `FT feed::central`, `FT timers`, `FT control_panel` |

Junção: `SUITE` = anterior **+22 − removidos declarados** (os 4 de `wayland_handler.rs`, os de `gpu_share.rs`,
os 5 de `pick_gpu`, os de `toplevels.rs` e os das threads do Canto). **Ponto de instalação:** conferências das Ondas 3 (Canto/Monitor), 5 e 6.

### Fase 5 — I/O fora da UI, medição, instalação final, limpeza

| Frente | Tasks, em ordem | Arquivos de que é dona | Verificação |
|---|---|---|---|
| 5-A NÚCLEO | 47b → 48 | `src/shell/app.rs`, `src/shell/services.rs`, `src/shell/ctl.rs`, `src/shell/proto.rs`, `scripts/medir-latencia.sh`, `tests/carga.sh` | `FT shell::app`, `FT shell::ctl`, `sh tests/carga.sh` |
| 5-B | 46 → 51-m | `src/central/{tiles,services,media,app,host}.rs`, `src/central/monitor/{mod,config}.rs`, `src/central/panels/service.rs`, `src/start/menu.rs`, `src/start/menu/{application,load,launch,resize_glue}.rs`, `src/shared/guards/ui_io.rs` | `FT shared::guards` |
| 5-C | 51 (menos 51-m) → 16c → 20c → 25c | `src/main.rs`, `src/bar/mod.rs`, `src/bar/popups/{host,proto}.rs`, `src/central/mod.rs`, `src/central/tray/**`, `src/central/panels/mod.rs`, `src/switcher/mod.rs`, `src/shared/guards/{mod,central}.rs`, `Cargo.toml`, `gaps.md`, `third_party/libcosmic-patches/`, `scripts/libcosmic-patched.sh` | `FT tests` (de `main.rs`), `FT shared::guards` |
| 5-D | 49 | `install.sh`, `setup.sh`, `config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom`, `extras/bin/cosmic-taskbar-update`, `tests/shell_units.sh`, `tests/setup_shortcuts.sh` | os dois scripts de teste, `sh -n install.sh setup.sh` |

Junção: `SUITE` = anterior **+7** (o teste que sai com a 16c já descontado) **− removidos declarados pela 51**. Depois: Task 52 (instalação, `medir-latencia.sh --carga`,
renderizador, 8 h). A remoção do patch do tiny-skia (parte da 51) espera o `Ruling` do renderizador: se a medição
ainda não foi feita, esse item fica para depois dela.

### Resumo e riscos entre frentes

- **Frentes por fase:** 6 · 6 · 4 · 6 · 4. **Ganho:** 25 sub-ondas em sequência → 5 fases (5 junções em vez de 25);
  o caminho mais longo cai de 25 para 14 tasks em fila (3 + 3 + 3 + 3 + 2).
- A fila do NÚCLEO (`shell/app.rs`: 1, 8, 14, 16b, 20, 25a, 28b, 33b2, 40e, 47b, 48) continua sendo o limite: é
  ela que dita a duração das Fases 2 a 4.
- **Fim das Fases 1 e 2 não é instalável** (ver acima). A integração em execução só é exercitada nas Fases 3 e 4:
  as conferências ao vivo dessas duas são obrigatórias antes de seguir.
- **Fase 4:** 22 (Canto) e 38 (mostrar desktop) mexem em metades do mesmo applet em frentes diferentes; 34, 21, 22,
  35–38 dependem em execução de 28b/33b2, que chegam na mesma junção — nenhuma frente consegue testar o conjunto
  antes dela.
- **Código morto temporário:** `PopupCommand`/`send_command` (até 16c), `panels::run` (até 20c), `switcher::run`
  (até 25c), `host::run` de aviso e os no-op de `monitor` (até a Fase 5). Avisos de "unused" são esperados.
- **`Cargo.toml`/`Cargo.lock`:** dono só na Fase 1 (1-A) e na Fase 5 (5-C). Feature nova de crate fora disso é
  junção do Diretor.
- **Disco:** 6 árvores com `target/` de release próprio (vários GB cada); conferir espaço antes de criar.

---

## Divergências da spec (o código real manda)

1. **Pins de 1.10 × 1.12.** O `cosmic-applets` `epoch-1.12.0` usa **os mesmos** `cctk`/`cosmic-protocols`
   (`c0cff4d`) e `sctk` (0.20.0) da 1.10. Muda só a libcosmic (`5a8bd94` → `be7937d`, 45 commits, 129 arquivos) e,
   por arrasto, `cosmic-panel-config` (`45340f5`), os crates de acessibilidade do `cosmic-settings` (`ee6ea8a`),
   `cosmic-settings-daemon` (`212f39a`) e `dbus-settings-bindings` (`6ccc9fb`). A Onda 0 é menor do que a spec supõe.
2. **"Pins declarados no `Cargo.toml`".** `rev` na dependência `libcosmic` cria duas cópias (os crates de
   acessibilidade pedem o git sem `rev`; `gaps.md`). O plano declara em `[package.metadata.pins]`, confere por
   teste contra o `Cargo.lock` e instala com `--locked`.
3. **Bandeja.** Na configuração instalada ela **já não** usa popups do `cosmic-panel`: o Canto abre zero
   `xdg_popup` (`central/corner.rs:6`), e a caixa e os menus são páginas `tray:<chave>` do host de painéis. O
   applet `--tray` com popups do panel (`tray/components/app.rs`) não é instalado. O que sobra: um host
   StatusNotifier por monitor (vira um, Task 22), conferir o arrastar ao vivo e apagar o applet morto (Task 51).
4. **Cartão de prévia do menu.** `start/menu/preview_card.rs` já desenha cada janela com
   `shared::preview_card::card`. Próprios do menu são o contêiner (raio 8, sombra), a máquina de hover (pura, fica)
   e a captura (sai). Não há "~400 linhas no estilo antigo" a substituir.
5. **Fixados.** As duas chaves guardam listas de sentido diferente: hoje a barra tem 5 e o menu 17 (com
   `group:`), e os textos são "Fixar na barra de tarefas" × "Fixar no Iniciar". Fundir numa lista muda a barra ou
   o menu (contra o não-objetivo de não mudar recursos). O plano unifica **o dono** (um leitor/gravador no shell,
   sincronizado em tempo real) e mantém as duas listas, até o usuário decidir.
6. **Logitech.** `logi` não tem superfície nem usa iced: manda `Notify` a `org.freedesktop.Notifications`, e quem
   desenha o OSD é o host de painéis. "Avisos Logitech no shell" = o serviço vira thread supervisionada.
7. **Laço de "Error trying to flush the wayland display".** A mensagem é do `calloop-wayland-source`
   (`flush_queue`); o worker do switcher sai nesse erro (`dispatch(..)?`), então quem ficou em laço foi a conexão
   principal do iced de um processo de sessão anterior. O conserto é `wl_health` (o processo sai) + limite de taxa.
8. **Série do monitor.** O `wl_output` não a entrega; vem do EDID em `/sys/class/drm/card*-<nome>/edid`.
9. **Superfície da prévia "pré-criada por saída".** Pelo iced, uma layer surface não se esconde sem destruir. O
   plano a cria na **intenção de hover** (280 ms antes de precisar) e a reaproveita entre apps. Manter mapeada com
   `input_zone` vazio é possível (`SctkLayerSurfaceSettings.input_zone`) e fica como caminho se a medição pedir.
   O mesmo vale para o menu Iniciar e os painéis (criados a cada abertura, como hoje).
10. **Código morto na barra.** `Taskbar.popup` nunca é `Some`: `Popup`, `PopupType` e os ramos de menu/prévia de
    `view_window` (`bar/app.rs:1634-2040`) não rodam. Saem na Task 34.
11. **`MemoryMin`/`MemoryLow`.** Numa unidade de usuário só protegem dentro de `user@.service`; contra o reclaim
    global é preciso um drop-in de sistema (sudo uma vez). `MemorySwapMax=0` vale sempre. Decide a medição.
12. **`OOMScoreAdjust` "baixo".** O piso para unidade de usuário é 100.
13. **Captura.** O memfd "vazado" depois de timeout é deliberado (`should_release`, `shared/capture.rs:40`: um
    compositor que perde o buffer pode cair). Fica; com deduplicação e cancelamento os timeouts rareiam.
14. **Ordem das ondas.** Unidades e instalação do shell vão na Onda 1 (sem a unidade, a barra não funcionaria ao
    fim da Onda 2); o script de carga e a medição "antes" vão na Onda 1 (o "antes" só existe antes da troca); o
    agendador de capturas vai na Onda 2 (é da prévia); cada unidade antiga sai junto da peça que entra no shell.
15. **`panic = "unwind"`** vale para o binário todo (applets também). Um gancho de pânico aborta fora de thread
    supervisionada, então applet e thread de UI continuam caindo inteiros, como hoje.
16. **Ícones servidos aos applets.** Vale para os ícones de app da barra (pré-rasterizados) e os pixmaps da
    bandeja. Os ícones simbólicos do sistema no Canto continuam resolvidos por nome pela libcosmic.
17. **Medição das metas.** O host não tem injeção de entrada: as latências são medidas do comando do applet em
    diante (`ctl simular`), e o "antes" só tem aproximações (`medir-antes.sh`). O trecho ponteiro → applet e a
    tecla → cliente conferem-se à mão.

## Perguntas que só o usuário responde

1. **Fixados:** lista única (a barra passa a ter os 17 do menu, ou o menu cai para 5) ou duas listas com um só
   dono (o plano assume esta)?
2. **Base de trabalho:** trabalhar no checkout principal da `main` (as mudanças não commitadas fazem parte da
   base) ou você commita a base e a entrega segue num worktree?
3. **Clipboard:** ao fechar o app de origem, a cópia passa a ser reoferecida só em texto, HTML, lista de arquivos
   e PNG (formatos ricos próprios de um app se perdem). Aceita?
4. **Atualização:** quando a versão do protocolo mudar, o `install.sh` reinicia o painel (a barra pisca uma vez).
   Aceita?

### Respostas do usuário (2026-12-11)

1. **Fixados:** duas listas ("Fixar na barra" e "Fixar no Iniciar"), um só dono no shell, sincronizadas em tempo real.
2. **Base:** checkout principal da `main`, com as mudanças não commitadas como base; todas as ondas em sequência,
   sem commit, parando só por `STATUS: PERGUNTA`.
3. **Clipboard:** aceito. Depois que o app de origem fecha, reoferecer só texto, HTML, lista de arquivos e PNG.
4. **Atualização:** aceito. O `install.sh` reinicia o painel quando a versão do protocolo muda.
