# cosmic-taskbar: shell único, rápido sob carga e estável por horas

Data: 2026-12-10 · Repositório: `~/Projetos/cosmic-taskbar` · Branch: `main` (escolha do usuário;
mudanças pendentes da main entram junto) · Claude não commita sem pedido explícito.

## Intenção

Hoje, com o PC ocupado (builds, agentes, jogo), a barra deixa de responder: a prévia das janelas
não aparece ou chega atrasada, o menu do botão direito não abre, apps "travam", e ao desligar ou
trocar um monitor as janelas vão parar no monitor errado. Ao longo de horas tudo piora. O usuário
quer que a barra **se comporte como parte do sistema**: sempre responde na hora, tem prioridade
sobre o resto, e "tudo pertence à barra, simples e rápido". Além de otimizar: priorizar e deixar
pronto (quente) o que a pessoa toca.

Segunda intenção: **ficar no COSMIC original e atualizável.** Nenhum fork do compositor nem do
panel; o que o projeto precisa do COSMIC, faz por fora.

## Decisões do usuário

- **Caminho B: um único processo residente ("shell")**, no estilo do `gnome-shell`, com prévia,
  menu do botão direito, menu Iniciar, Central (painéis, bandeja, área de transferência,
  notificações, mídia, sensores), Alt+Tab e avisos Logitech. Nos painéis ficam só applets finos.
  Isso **reverte de propósito** a decisão de 30/10 ("processos separados, uma queda não derruba
  tudo"); a mitigação está em Arquitetura → Falhas.
- **Pacotes do COSMIC ficam originais** (CachyOS 1.12). Os forks `cosmic-comp-aenes`
  (`~/Projetos/cosmic-cosmetics-foco`, 1.10) e `cosmic-panel` (`~/Projetos/cosmic-panel`, 1.11,
  112 linhas não commitadas) ficam guardados e **não** voltam.
- **Notificações, Alt+Tab e avisos (Logitech) continuam no processo da barra** (visual da barra),
  não voltam para `cosmic-notifications` / Alt+Tab do COSMIC / `cosmic-osd`.
- O "original e atualizável" vale para todo o resto: a barra passa a usar a libcosmic da
  época 1.12, com o mínimo de patches.
- **Um só design e um só carregamento** (pedido de 2026-12-10): reaproveitar processos,
  visuais e recursos; evitar redesenhos; tudo centralizado para simplificar e reduzir. Inclui
  unificar o cartão de prévia: o menu Iniciar ("Abertos") passa a usar o cartão da barra, o que
  muda o visual dessa seção do menu (aceito pelo usuário).

## Achados que motivam o desenho (medidos em 2026-12-10, 5 h de sessão)

- 19 processos `cosmic-taskbar` (3 monitores: DP-1, HDMI-A-1, DP-3), ~250 MB PSS somados.
  `--menu` (15 MB) e `--taskbar-popups` (13 MB) estavam **parcialmente no swap (zram)**: o hover
  precisa trazer a memória de volta antes de responder.
- Prioridades: applets e popup-host herdam nice -12 do `cosmic-panel`; `central-panels`
  (Nice 2, CPUWeight 60), `cosmic-switcher` (Nice 0), clipboard/notificações/logi (sem
  prioridade) ficam **abaixo do Claude Code (nice -8)**.
- Popup-host iniciado sob demanda (`proto.rs:140`, `spawn_host`); a barra espera 30×50 ms e
  **descarta o comando em silêncio**. Cada comando abre uma conexão nova → ordem não garantida
  (um HideAll atrasado fecha o menu recém-aberto). Menu pode ficar "aberto" sem aparecer
  (Unfocused ignorado antes de 150 ms) e, enquanto isso, toda prévia é descartada (`host.rs:297`).
- Captura: todas as janelas a cada 1 s, fila serial sem deduplicação, timeout de 2 s, memfd
  vazado (limitado) após timeout (`shared/capture.rs:35-45`); `Handle::from_rgba` novo por
  janela por segundo.
- I/O síncrono na thread de UI: varredura de `.desktop` (`bar/app.rs:771`), `Config::new` em
  fixar/desafixar (`bar/app.rs:2290`), câmera (`central/tiles.rs:107`), `config::modified()` no
  Monitor. `central/services.rs` abre uma conexão D-Bus nova por chamada.
- Disco: cache de capas sem limpeza (31 MB, 3 220 arquivos); imagens do clipboard cruas
  (4,9 MB para 2); clipboard lê todos os MIME (até 32 MB em RAM por cópia); `notifications.json`
  e `clipboard.json` reescritos inteiros (e relidos) a cada mudança.
- Logs: 6 915 "Error trying to flush the wayland display" em 24 h, todos de **um** processo do
  switcher (pid de sessão anterior): loop de erro sem saída.
- Compositor: `cosmic-comp` com 300 MB PSS / pico 602 MB e 328 fds (46 memfd) em 5 h; issues
  upstream abertas sem correção na 1.12 (hotplug: #3158, #3018, #2931, #2421; memória: #2265,
  #2073, PR #2500). O guardião de área única (`src/switcher/wayland.rs`) já dispara ~18×/dia.

## Objetivos

1. **Shell residente**: um processo `cosmic-taskbar shell`, iniciado com a sessão, nunca "frio",
   dono de toda superfície que a pessoa toca e de todos os serviços de fundo.
2. **Applets finos** por monitor (os IDs atuais continuam, o painel do usuário não muda): só
   desenham e repassam entrada. Sem captura, sem varredura de disco, sem conexões Wayland
   paralelas próprias.
3. **Nada se perde**: todo comando de applet chega ao shell, na ordem, ou é substituído por um
   mais novo do mesmo tipo (hover). Nunca descartado em silêncio.
4. **Prioridade de sistema**: shell e applets à frente de builds e agentes na CPU; memória do
   shell protegida e fora do swap.
5. **Thread de UI sem I/O**: nenhuma leitura/escrita de disco, D-Bus síncrono, spawn ou espera
   por compositor dentro de `update()`/`view()`/`subscription()`.
6. **Prévia e menus confiáveis**: máquina de estados sem estado preso; capturas só do que está
   visível, deduplicadas, canceláveis, com texturas reaproveitadas.
7. **Monitores**: o shell lembra em que saída/área cada janela estava e a devolve quando a saída
   volta (contorno de cliente; o compositor fica original).
8. **Estável por horas**: caches e históricos com teto de bytes e limpeza; escrita em disco
   agrupada; logs com limite de taxa e sem loops de erro; o shell mede a si mesmo (PSS, fds,
   threads) e ao `cosmic-comp`, e registra.
9. **Atualizável**: libcosmic da época 1.12 fixada por `rev`; patches próprios só onde não houver
   alternativa, cada um justificado.
10. **Um só design, um só carregamento, sem redesenho à toa** (ver seção própria): um sistema de
    design único (tokens + componentes) para todas as superfícies; cada recurso (tema, fontes,
    ícones, `.desktop`, miniaturas) carregado uma vez e compartilhado; só redesenha o que mudou.

### Metas medidas (critério de pronto)

Sob carga artificial (todos os núcleos ocupados + pressão de memória, script em `scripts/`),
3 monitores, com o jogo fechado:

| Interação | Meta p95 |
|---|---|
| Hover parado → prévia visível (após o atraso de 280 ms) | ≤ 150 ms além do atraso |
| Botão direito → menu visível | ≤ 100 ms |
| Super → menu Iniciar visível | ≤ 120 ms |
| Clique no ícone → janela ativa | ≤ 100 ms |
| Comandos perdidos | 0 |

E em 8 h de uso normal: PSS do shell cresce < 10 % após a 1ª hora; fds e threads estáveis;
zero linhas de log repetidas > 10/min.

## Não objetivos

- Não mexer no código do `cosmic-comp`, `cosmic-panel`, `cosmic-settings` etc. (nem fork, nem
  patch). Os panics de hotplug do compositor e o crescimento de memória dele **não** são
  corrigidos; o shell só contorna e mede.
- Não trocar o `cosmic-panel` por um painel próprio.
- Não mudar o visual nem os recursos da barra, menu, Central, Alt+Tab e avisos (exceto onde o
  visual depende de algo removido, e então com OK do usuário).
- Greeter (`greeter/`, binário isolado em `/usr/local/bin`), `extras/` (display-guard, EDID,
  backup, sync), painel de controle (`control_panel`): fora do escopo, exceto ajustes de
  instalação que o novo processo exigir.

## Anti-objetivos (falha mesmo que compile)

- Qualquer superfície que a pessoa toca pior ou mais lenta que hoje em repouso.
- Uma falha de um serviço de fundo (ex.: bandeja, clipboard) derrubar o processo inteiro; ou
  uma falha de UI deixar a barra sem superfícies por mais de 1 s.
- Instalação que exija sudo para funcionar a cada atualização do COSMIC, ou que sobrescreva
  arquivos de pacote.
- Testes afrouxados para passar.

## Abordagens consideradas

| | Como | Troca |
|---|---|---|
| A | Manter 19 processos e corrigir prioridade, conexão e captura | Menor risco; a barra continua sendo peças frias conversando |
| **B (escolhida)** | Um processo residente com tudo; applets finos | O mais "nativo" e sempre quente; uma queda total afeta tudo (mitigado) |
| C | Dois residentes: interativo × fundo | Isola rajadas de fundo; mais IPC e dois pontos de reinício |

## Arquitetura

### Processos

| Processo | Quem inicia | Faz |
|---|---|---|
| `cosmic-taskbar shell` | unidade systemd do usuário (com socket activation), na sessão gráfica | Todas as superfícies layer-shell (prévia, menu de contexto, Iniciar, Win+X, painéis do Central, popups da bandeja, Alt+Tab, toasts/OSD); serviços (clipboard, notificações D-Bus, mídia, sensores, Logitech/hidraw, guardião de janelas e monitores); estado de janelas (toplevels), fixados, ícones e `.desktop` |
| applet `taskbar`, `start`, central `corner`, central `monitor` | `cosmic-panel`, um por monitor (como hoje) | Desenhar ícones/zoom/salto e repassar entrada; recebem do shell o estado já pronto |

Somem como processos próprios: `--taskbar-popups`, `--menu`, `--tools`, `central --panels`,
`central --clipboard`, `central --notifications`, `switcher`, `logi`. As unidades systemd deles
saem e o `install.sh` as remove/desativa. Os modos podem continuar como subcomandos de
depuração, mas não são mais instalados.

### Conexão applet ↔ shell

- **Um socket Unix por applet, persistente**, aberto na inicialização, com mensagens em
  quadros (tamanho + payload) e número de sequência. Uma única tarefa escritora por applet
  garante a ordem.
- **Socket activation** (`.socket` do systemd): o socket existe desde o início da sessão; se o
  shell está subindo ou reiniciando, o kernel enfileira a conexão. Applet nunca dá `spawn` no
  shell.
- Se a conexão cai, o applet reconecta com backoff curto e **reenvia o estado**
  (hover atual, saída, geometria). Comandos de hover são "o mais recente vence"; comandos
  discretos (abrir menu, clicar) entram numa fila curta e nunca são descartados sem log.
- Shell → applet: fluxo de estado (lista de janelas por app, fixados, contadores/progresso,
  ícones resolvidos, ativo/urgente). O applet só desenha.

### Prioridade e memória

- Shell numa slice própria do usuário com peso de CPU alto e I/O alto, `MemoryLow`/`MemoryMin`
  protegendo o conjunto de trabalho, `MemorySwapMax=0`, `OOMScoreAdjust` baixo, `TasksMax` e
  `MemoryMax` com folga, `Restart=always`, watchdog.
- **Meta, não meio:** sob carga o shell deve ganhar a CPU de processos com nice -8 do Claude
  Code. O meio (peso de cgroup, `Nice` negativo via capacidade, `rtkit`/latency-nice, ou o
  classificador de cgroups do usuário reservar peso) fica para o construtor, provado pela medição.
  Restrição: nada que precise de sudo a cada atualização do COSMIC; um drop-in instalado uma vez
  é aceitável.
- O classificador de cgroups do usuário (`~/.local/share/cgroup-classificador`) não pode mover
  o shell nem os applets para slices com teto.

### Falhas (mitigação da escolha B)

- Cada subsistema roda isolado em tarefa/thread própria; panic de subsistema é capturado,
  registrado e o subsistema reinicia sem derrubar o processo (ex.: a bandeja cai, a prévia
  continua).
- Queda do processo: systemd reinicia em ≤ 1 s; socket activation segura as conexões; applets
  reenviam estado; superfícies reaparecem. A barra no painel nunca some (é o applet).
- Estado persistente (fixados, históricos) sobrevive a reinícios.

### Thread de UI

- Varredura de `.desktop`, ícones, `cosmic-config` (leitura e escrita), câmera, sensores,
  arquivos de config do Monitor: em tarefas de fundo com cache e invalidação por evento
  (inotify/cosmic-config watch).
- Uma conexão D-Bus de sessão compartilhada no shell (fim de `Connection::session()` por chamada).
- `spawn` de processos (lançar apps, painel de controle) fora de `update()`, sem thread de
  `wait` por processo (reaper único).
- Canais entre threads Wayland e UI sem `block_on` que possa travar o loop do compositor:
  descarte/coalescência explícitos quando cheio.

### Prévia, menus e capturas

- Máquina de estados única para superfícies transitórias (prévia, menu de contexto, Win+X,
  bandeja), com geração/token em **todos** os comandos de fechar; o "toggle" usa visibilidade
  real; nenhum estado "aberto" sem superfície mapeada (timeout de confirmação).
- Capturas só das janelas do app em hover, deduplicadas por janela, canceladas ao sair; uma
  única fila; refresh de 1 s só enquanto visível; texturas reaproveitadas quando o tamanho não
  muda. Superfície da prévia pré-criada por saída e reaproveitada.
- A bandeja deixa de depender dos popups do `cosmic-panel` (cuja correção estava no fork):
  seus menus passam a ser superfícies do shell como os demais.

### Monitores e janelas

- O shell guarda, por janela, a saída (identificada por nome **e** fabricante/modelo/série
  quando disponível) e a área de trabalho. Quando uma saída some, registra para onde as janelas
  foram; quando volta (mesma identidade), devolve todas, inclusive as movidas à mão (ver
  Decisões). Usa `zcosmic_toplevel_manager_v1`
  (mover para área/saída), já usado no projeto.
- Absorve o guardião de área única de `src/switcher/wayland.rs`.
- Applets e superfícies do shell reagem a saídas que somem/voltam sem reiniciar.

### Disco, caches e logs

- Capas: teto de bytes e idade, limpeza na inicialização e periódica.
- Clipboard: imagens guardadas reduzidas (teto de lado e de bytes) + miniatura gerada fora da
  thread do serviço; leitura de MIME só dos formatos que o histórico usa e dos que reofertamos,
  com teto; teto total em disco; fixados com teto.
- Notificações: corpo com teto; imagens de toast carregadas em miniatura.
- Escrita em disco agrupada (debounce) e sem reler o arquivo a cada mudança; estado em memória
  é a fonte.
- Logs com limite de taxa por mensagem; erro fatal de conexão Wayland encerra o subsistema e
  ele reconecta (fim do loop de flush).
- Auto-medição: a cada 15 min, PSS/fds/threads do shell e do `cosmic-comp` no journal, para
  comparar ao longo das horas.

### Um só design, um só carregamento, sem redesenho à toa

- **Sistema de design único** em `src/shared/` (ou módulo equivalente): tokens (cores, raios,
  espaçamentos, sombras, tipografia, durações e curvas de animação/molas) e componentes
  (cartão de prévia, pílula de título, item de menu, botão, cartão do Central, toast) usados por
  **todas** as superfícies (barra, menu, Central, Alt+Tab, bandeja, avisos). Nenhuma superfície
  define cor, raio ou animação própria fora dos tokens. Hoje há duplicação: tokens de estilo,
  `start/menu/preview_card*.rs`/`preview_ui*.rs` (~400 linhas no estilo antigo), `bar/texts.rs` e
  `start/texts.rs`, fixados em duas chaves (`gaps.md`). Tudo isso converge.
- **Um carregamento por recurso, no shell**: tema COSMIC, fontes, índice de `.desktop`, ícones
  (resolvidos e pré-rasterizados por tamanho), miniaturas de janelas, capas de mídia e textos são
  carregados uma vez, guardados em cache em memória com invalidação por evento, e servidos a
  todos os subsistemas. Os applets recebem do shell o ícone já resolvido (o meio, como memória
  compartilhada ou cache em disco pré-rasterizado, fica para o construtor), sem varrer disco nem
  rasterizar por conta própria.
- **Uma fonte de verdade por dado**: uma lista de janelas (toplevels), uma lista de fixados, um
  estado de mídia, um estado de rede/áudio etc., no shell; os subsistemas e applets assinam.
  Fim das várias conexões Wayland paralelas que hoje repetem a mesma lista (barra, menu,
  switcher, popups, show-desktop).
- **Superfícies reaproveitadas**: superfícies layer-shell são criadas uma vez por saída e
  escondidas/mostradas, não destruídas e recriadas a cada uso, quando o protocolo permitir.
- **Sem redesenho à toa**: `view()` só reconstrói o que mudou (memoização/`lazy` por item,
  estado imutável comparável); handles de imagem e texturas reaproveitados quando o conteúdo não
  muda; animações só enquanto animam (como hoje) e parando por superfície invisível; nenhum
  timer periódico acorda a UI sem algo visível para atualizar.
- **Meta medida**: com tudo parado, 0 % de CPU e nenhum quadro desenhado em nenhum processo da
  barra; o PSS total (shell + applets) menor que os ~250 MB de hoje.

### Atualizável

- Hoje a libcosmic **não tem `rev`** (só o `Cargo.lock` fixa `5a8bd94`) e os pins de
  `sctk`/`cosmic-protocols` seguem o `cosmic-applets` **epoch-1.10.0** (`Cargo.toml:63`); os patches
  de `third_party/libcosmic-patches` já estão desligados (`[patch]` comentado). O trabalho real é
  **migrar de 1.10 para 1.12** (libcosmic, sctk, cosmic-protocols iguais ao `cosmic-applets`
  1.12 instalado), em **onda própria**, antes da fusão dos processos, com a suíte verde.
  Depois da migração, os pins ficam declarados no `Cargo.toml` (não só no lock), e o patch do
  tiny-skia desligado sai do repositório se não voltar a ser usado.

### Decisões do construtor já tomadas (revisão de 2026-12-10, marcadas como chamada do Claude)

- **Isolamento de falha** (Claude): o perfil release hoje é `panic = "abort"` (`Cargo.toml:60`),
  que mata o processo em qualquer thread. O shell passa a `panic = "unwind"`; **serviços de fundo**
  (clipboard, notificações D-Bus, bandeja/StatusNotifier, mídia, sensores, Logitech, captura,
  guardião) rodam em threads/tarefas com `catch_unwind` e reinício próprio. Um pânico na **thread
  de UI** (update/view de qualquer superfície) reinicia o shell inteiro pelo systemd em ≤ 1 s,
  com socket activation e reenvio de estado dos applets. Isso substitui o anti-objetivo "falha de
  subsistema derruba tudo" pela leitura: *falha de serviço de fundo não derruba nada; falha de
  UI custa ≤ 1 s*.
- **Atalhos** (Claude): Super, Super+X e Alt+Tab continuam saindo do `cosmic-settings-daemon`
  (que só sabe dar spawn). O comando passa a ser um cliente mínimo (`cosmic-taskbar` em modo
  cliente, sem iced/Wayland) que escreve uma mensagem no socket do shell e sai. A meta de 120 ms
  conta da tecla. Os nomes legados (`cosmic-ext-applet-start --tools`) continuam como symlinks.
- **Arrastar na bandeja** (Claude): a caixa da bandeja e seus menus viram superfícies do shell,
  então o arrastar de ícones dentro dela é interno ao shell e não passa pelo DnD do
  `cosmic-panel` (o grab preso do panel 1.12 original deixa de afetar). O recurso fica.
- **Devolução de janelas** (decisão do usuário, 2026-12-10): quando uma saída volta, **todas** as
  janelas que estavam nela voltam, inclusive as que a pessoa moveu à mão para outra saída nesse
  meio-tempo. Janelas abertas depois que a saída sumiu não se movem. O guardião de área única
  não "resgata" de novo uma janela recém-devolvida (a devolução tem precedência e o guardião
  ignora a janela por alguns segundos, para não brigarem em laço). (Claude:) o mapa
  janela→saída sobrevive a reinícios do shell (em disco, por sessão) e é descartado num login
  novo.
- **Identidade de monitor** (Claude): nome da saída + EDID (fabricante/modelo/série) quando
  houver; se o EDID vier vazio ou genérico (caso conhecido do HDMI-A-1), vale só o nome.
- **Renderizador** (construtor decide, com medição): o shell terá um só backend
  (`ICED_BACKEND` vale para o processo); escolher entre wgpu e tiny-skia medindo PSS, VRAM e
  latência das metas.

## O que fica para o construtor

- Formato das mensagens do socket (serde/bincode/JSON em quadros), desde que versionado.
- Como hospedar várias "apps" iced num processo (um `cosmic::app` multi-janela com subsistemas
  como módulos, ou equivalente), desde que cumpra isolamento de falha por subsistema.
- O meio exato de prioridade de CPU (ver Prioridade), provado pela medição.
- Tetos numéricos de caches (com valores sensatos e documentados).
- Ordem de migração: o plano deve permitir que a barra funcione a cada onda (migração
  incremental: primeiro o shell hospeda popups+menu, depois Central, depois serviços).

## Verificação

- `cargo test --release` verde (linha de base: 1 119 passando, 0 falhas, 5 ignorados).
- Testes novos para: fila/ordem/reconexão do socket; máquina de estados de superfícies
  (incluindo HideAll atrasado e Unfocused precoce); deduplicação/cancelamento de capturas; mapa
  janela→saída (some/volta/identidade diferente); tetos de cache e debounce de escrita.
- Script de carga + medição de latência (as metas acima), rodado antes e depois, **só com o
  jogo fechado** (checar com `flatpak-spawn --host pgrep`).
- Medição de 8 h com a auto-medição do shell.
