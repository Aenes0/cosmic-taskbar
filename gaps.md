# Lacunas conhecidas

- **Compartilhado até aqui** (`src/shared/`): molas e interruptor de movimento, idioma dos textos
  (português, francês, inglês; antes 6 cópias da regra), a inicialização do log (antes 3), a
  captura de miniaturas (a do menu, que a barra passou a usar) e o cartão de prévia.
- **Central e logi-osd (03/11)**: importados com histórico em `src/central/` e `src/logi/`; o
  Central foi portado do libcosmic d4d71fd para o 5a8bd94 (2 mudanças: ação de superfície com o
  tipo da mensagem). Memória total 263 -> 232 MB (PSS+SwapPss), threads 145 -> 135.
- **Avisos do logi-osd sem o estilo próprio**: ele manda dicas `x-estilo`, `x-tom`, `x-pontos` que
  só o daemon `notificacoes` (depreciado, nunca em uso) desenhava; o daemon do COSMIC as ignora e
  mostra uma notificação comum.
- **Bandeja reconstruída (03/11)**: `popups.rs` e o applet `--tray` (nunca instalado) foram apagados; a
  bandeja é a página `tray:<chave>` do host de painéis do shell. A "loteria" do ^ era do `cosmic-panel`
  (popup com grab destruído pelo applet deixava entrada morta): corrigido no fork `~/Projetos/cosmic-panel`
  (branch `aenes`, pacote `cosmic-panel-aenes`). **Pendente: arrastar ícones na bandeja do Canto não foi
  conferido ao vivo nesta entrega.**
- **Painel de medições lê a GPU pela libnvidia-ml** (temperatura e uso): é leitura de sensor, não
  renderização.
- **Medido (30/10)**: barra parada 0% de CPU; varrendo os ícones com o mouse, mediana 12% e pico
  32% de um núcleo a 60 quadros/s (zoom). Arredondar o ícone para pixel inteiro não mudou nada.
  Baixar o animador do zoom para 30 quadros/s deve cortar pela metade, ao custo de suavidade.
- **Prévia no pior caso**: janelas de título com muitas letras largas ou ideogramas podem estourar
  a estimativa de largura (0,56 do tamanho da fonte por letra) e ser cortadas antes do esperado.
- **Menu: fade de conteúdo**: o menu desliza inteiro, mas não esmaece (um menu não esmaece como
  um todo sem apoio do compositor).
- **Vault Brain**: nota de feature e ADR da unificação ainda não escritas (servidor MCP do
  Obsidian fora do ar nas sessões de 30/10 e 03/11).
- **Arquivos antigos em ~/.local/bin**: `cosmic-ext-applet-tray`, `logi-osd.antes-notificacoes` e
  `print-recorte.antes-notificacoes` não são usados por nada.
- **libcosmic sem `rev` no Cargo.toml** (o pin só existe no `Cargo.lock`): um `cargo update` sem cuidado
  pode saltar de versão, como aconteceu ao tirar o `[patch]` (foi para `95236a9` e não compilou). Não dá
  para pôr `rev` só no nosso: os crates de acessibilidade do cosmic-settings pedem o libcosmic pelo git
  sem `rev`, e duas fontes viram duas cópias, com tipos que não se encaixam. Os pins da época 1.12
  (`be7937d` etc.) estão em `[package.metadata.pins]` do `Cargo.toml` e `shared::pins` confere cada um
  contra o `Cargo.lock` (uma só revisão por fonte). Para mover: `cargo update -p <pacote> --precise
  <sha>`, um pacote por vez; cada `-p` solta as dependências do pacote e pode levar a libcosmic ao HEAD
  (a ida e a volta entre libcosmic e cosmic-panel/cosmic-settings-daemon não fecha por `-p`: o que
  funcionou foi ajustar à mão a revisão (e a versão) dessas entradas no `Cargo.lock`).
- **zbus 5 no nosso crate, zbus 6 na libcosmic be7937d** (e no `cosmic-applets` 1.12): o lock tem as duas.
  Trocar a nossa para 6 muda a API em ~20 arquivos (builders de proxy, `RequestNameFlags`, `Icon: Type`…);
  por isso `shared::gpus` (o `switcheroo-control` virou `switcheroo-control-zbus`, zbus 6) e
  `shared::desktop_exec` (o `spawn_desktop_exec` saiu da libcosmic para o `cosmic-launch`, que pede
  conexão zbus 6) refazem o que faziam, em zbus 5.
- **Arquivos grandes** (acima do teto de 800 linhas do repositório, `wc -l`): `src/central/app.rs` 3268,
  `src/central/pages.rs` 3031, `src/central/services.rs` 2762, `src/control_panel/mod.rs` 2380,
  `src/shell/server.rs` 1751, `src/central/monitor/mod.rs` 1685, `src/central/monitor/panels.rs` 1657,
  `src/central/widgets.rs` 1532 e `src/central/panels/mod.rs` 1194. `src/bar/app.rs` caiu para ~750 e o
  applet da bandeja foi apagado. Dividir só quando houver mudança neles.
- **Greeter: estilos novos sem prova ao vivo** (24/11): CPU com o bloqueio parado, rotação de papel de
  parede preservando o texto digitado e troca de sessão no login não foram exercitados (o host não tem
  injeção de teclado; prints cortados a pedido). Fontes Inter/Nunito dependem de
  `sudo pacman -S inter-font ttf-nunito`; sem elas os estilos usam a fonte do sistema.
- **Tela de login do boot ainda é a oficial**: `extras/greeter/apply-greeter.sh` (cria
  `aenes-greeter.service` como display-manager, sem tocar no pacote `cosmic-greeter`) nunca rodou
  com sudo; o bloqueio da sessão usa o fork via `~/.local/bin/cosmic-greeter`.
- **Medição das metas por simulação**: o host não tem injeção de entrada, então as latências se medem do
  comando do applet em diante (`ctl simular`); os trechos ponteiro→applet e tecla→cliente se conferem à
  mão.
- **Patch do tiny-skia** (`third_party/libcosmic-patches/`, `scripts/libcosmic-patched.sh` e o bloco
  `[patch]` comentado no `Cargo.toml`): fica até o Ruling do renderizador na verificação final (Task 52);
  remover depois dele, se a medição confirmar.
- **Código que fica para a junção da Fase 5 (Diretor)**: `GpuSource` e `Depth.gpu` (`sample.rs`,
  `metrics.rs`, `sensors.rs`) e `sample::share_gpu` (depois da 51-m).
- **Avisos de código morto que sobram fora desta frente**: `HideNow` no menu; `anim::magnification` com
  `fx::pitch_of` e `DEFAULT_PITCH_PX`; o modo avulso `in_shell = false` de panels e switcher, só
  alcançável por `Application::init`, que nada chama.
- **`Event::Connected(())` no watcher da bandeja**: virou unidade sem conteúdo porque ninguém lia a
  conexão; uma variante sem campo pede tocar `background.rs`.
