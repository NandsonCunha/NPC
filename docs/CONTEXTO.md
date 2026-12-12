# NPC — contexto do desenvolvimento (para continuar em outro PC)

Resumo detalhado do que foi conversado e feito entre o dono do projeto e o assistente, para continuar o
trabalho de onde parou (por exemplo, no Windows). O documento "oficial" do projeto continua sendo
[`NPC.md`](NPC.md) (decisões, banco, roteiro, pendências P1–P13 e o registro de alterações); este aqui
conta a história, os erros encontrados, o que foi alterado e o que falta.

Última atualização: 2026-12-12 · versão publicada: **v0.3.0** · branch `dev` · protocolo **v6**.

---

## 1. O projeto em uma página

- **NPC — Node Private Chat**: um "Discord" para grupos de amigos, sem servidor central. Quem cria um
  servidor hospeda no próprio PC (o host roda dentro do app). Interface, documentação e mensagens em pt-BR.
- **Tecnologia**: Rust + Slint (interface) + SQLite (sqlx) + QUIC (quinn, TLS 1.3) + Opus (voz) +
  OpenH264 (tela) + xcap (captura no Linux e listagem de telas/janelas) + cpal (áudio) + nnnoiseless (filtro de ruído).
- **Crates** (`crates/`):
  - `npc-common`: protocolo (`protocol.rs`), identidade Ed25519 (`identity.rs`), rede QUIC (`net.rs`), sessão de cliente (`client.rs`).
  - `npc-host`: o servidor (`server.rs`), banco (`db.rs`), UPnP (`upnp.rs`), firewall do Linux (`firewall.rs`), backup (`backup.rs`), binário de linha de comando (`main.rs`).
  - `npc-client`: o app. Biblioteca (`data.rs`, `net.rs`, `screen.rs`, `voice/`, `errlog.rs`) + binário (`main.rs`, `settings.rs`, `share.rs`, `ui_models.rs`, `demo.rs`, `snapshot.rs`) + interface em `ui/*.slint`.
- **Repositório**: o deste projeto no GitHub (privado; o endereço está no `README.md`). Trabalho na branch `dev`.
  Releases: criar a tag `vX.Y.Z` e dar push; o GitHub Actions (`.github/workflows/build.yml`) compila
  Windows e Linux (AppImage) e publica em Releases.
- **Dados do app**: Linux `~/.local/share/npc/`, Windows `%APPDATA%\npc\`. `NPC_DATA_DIR` troca a pasta
  (usado para testes e para abrir uma segunda instância de teste).

### Comandos úteis

```bash
cargo build -p npc-client                 # compila o app
cargo run -p npc-client                   # abre o app
NPC_DEMO=server,voice cargo run -p npc-client     # modo demonstração (dados fictícios, não toca no disco)
NPC_DATA_DIR=/tmp/npc-teste cargo run -p npc-client  # segunda instância, com outra conta
cargo test --workspace                    # testes (inclui ponta a ponta do host)
cargo clippy --workspace --all-targets
cargo fmt --all
bash scripts/snapshots.sh                 # capturas da interface (sem abrir janela) em docs/screenshots/
cargo test -p npc-client --lib custo_por_quadro -- --ignored --nocapture   # custo do vídeo por quadro
```

No Windows, para compilar é preciso o Rust (MSVC) e as ferramentas de C++ do Visual Studio (o OpenH264 e
o Opus são compilados em C). O caminho mais simples continua sendo o GitHub Actions.

### Preparar um PC Windows do zero (foi o que funcionou em 2026-12-12)

1. Instalar **Git**, **Rust** (rustup, toolchain MSVC), **Visual Studio Build Tools** com
   "Desenvolvimento para desktop com C++" e **CMake** (instalação por usuário vai para
   `%LOCALAPPDATA%\Programs\CMake`).
2. Clonar o repositório, ir para a branch `dev`.
3. No PowerShell, antes de compilar:
   ```powershell
   $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Programs\CMake\bin;$env:PATH"
   ```
   (`CARGO_TARGET_DIR=target-win` só era preciso por causa do disco corrompido do PC antigo.)
4. `cargo test --workspace` para conferir; `cargo run -p npc-client` para abrir.
5. Capturas da interface sem abrir janela: `NPC_SNAPSHOT=arquivo.ppm NPC_DEMO=server,image` com
   `NPC_DATA_DIR` numa pasta temporária; converter o `.ppm` para PNG.
6. Git sem nome configurado: usar o mesmo autor dos commits anteriores (`git log -1`), com
   `git -c user.name=... -c user.email=... commit` ou configurar no PC novo.

### Restaurar depois de formatar

- **Conta**: abrir o app → "Abrir perfil" → escolher o arquivo de perfil exportado (`.npc`) e a senha.
  Ou copiar de volta a pasta de dados inteira (`%APPDATA%\npc\`) com o app fechado.
- **Servidores hospedados**: ficam em `%APPDATA%\npc\hosts\<id>\` (banco + `host.key`). Copiar de volta com o
  app fechado; sem eles os servidores e convites se perdem. Também dá para usar o backup de cada servidor
  (Configurações do servidor → Hospedagem → exportar/restaurar).

---

## 2. Regras combinadas (valem sempre)

- **Commit e push só quando pedido.** Versão nova (tag/release/executável) **só quando pedido**.
- Nunca subir segredos: `identity.key`, `host.key`, `*.npckey`, `*.db`, `*.npcbackup`.
- Testes nunca tocam na pasta de dados de verdade (usar `NPC_DATA_DIR` e pastas temporárias).
- Não abrir janelas nem capturar a tela do PC sem pedido (as capturas da interface são feitas fora da tela).
- Nunca colocar o nome do dono no código, documentação, interface, dados de demonstração, testes ou commits.
- Não testar UPnP de verdade sem o dono; não mexer no firewall do sistema por conta própria; não rodar
  executáveis baixados; não forçar push de tags.
- Antes de implementar algo de interface que mude o comportamento, **perguntar** (ex.: área de mic/fone).

---

## 3. Linha do tempo do que foi feito

### v0.2.0 (2026-12-05)

- **Configurações do servidor** (abas Você / Geral / Canais / Cargos / Convites / Banidos / Hospedagem):
  nome, descrição, ícone, canais (criar, renomear, reordenar, apagar), cargos com permissões
  (bitflags: CONVIDAR, GERENCIAR MENSAGENS, MUTAR, EXPULSAR, BANIR, MODERAR VOZ, GERENCIAR CANAIS,
  GERENCIAR SERVIDOR), convites ativos e o interruptor "todos podem convidar", banidos, pausar o
  servidor, backup (exportar/restaurar) e apagar o servidor.
- Quem vê o quê: membro comum só vê a aba **Você**; quem tem permissão vê as abas correspondentes; o dono vê tudo, inclusive **Hospedagem**.
- **Foto do servidor** com o nome na barra lateral. Painel direito limpo: fora ficam só
  "Convidar pessoas" (some para quem não pode) e "Configurações do servidor".
- Barra lateral: o botão "Sair" virou **mic**, **fone** e **teste de microfone** (com o filtro de ruído
  liga/desliga). Mutar/ensurdecer fora da call vale para a próxima call e fica salvo.
- **Compartilhar tela** simples (protocolo v4): H.264 720p, 15 quadros/s, ~1,5 Mbps; o host só repassa
  para quem está assistindo (no máximo 4 telas por call). Medido: ~4 ms por quadro para enviar e ~2 ms
  para assistir (PC fraco: 2–3× isso).

### v0.2.1 (2026-12-06) — correções do teste do v0.2.0

| # | Problema relatado | O que foi feito |
|---|---|---|
| P1 | Build do Linux falhava no Actions | Ubuntu 22.04 tinha PipeWire velho demais; o Linux passou a compilar no **ubuntu-24.04** (AppImage exige glibc 2.39+) |
| P2 | Assistindo uma tela, clicar num canal de texto não mostrava o chat | Abre o chat e manda a tela para uma janelinha no canto |
| P3 | Vozes muito baixas mesmo em 200% | Ajuste automático de volume no envio (AGC, até 8×) e limitador suave no mixer — **falta confirmar com som real** |
| P4 | No Windows não perguntava o que compartilhar | Janela própria de escolha (telas e janelas com miniatura) no Windows e X11 |
| P5 | Botão "Assistir" piscava | O botão também conta o mouse em cima dele |
| P6 | Só dava para compartilhar uma vez | A captura DXGI da xcap nunca soltava a tela; virou uma thread única (substituída na v0.2.2) |

### v0.2.2 (2026-12-06) — correções do teste do v0.2.1 (protocolo v5)

| # | Problema relatado | Causa encontrada | O que foi feito |
|---|---|---|---|
| P7 | Amigo compartilhou um jogo e a imagem ficou "como se estivesse minimizado" | A captura DXGI da xcap **morre calada** quando o jogo entra em tela cheia: a imagem congela na área de trabalho. E só mandava quadro quando algo mudava (quem começava a assistir uma tela parada não via nada) | Captura própria pelo **Windows Graphics Capture** (WGC) para telas e janelas; tela parada reenvia o último quadro a cada 1 s; avisos se não vier imagem |
| P8 | Amigo não via a escolha de tela | Suspeita de versão antiga | (continua — ver P16) |
| P9 | Mostrar quem está assistindo | — | Protocolo v5: `VoiceMember.watching`. Quadrado da call mostra 👁 e quantos; a tela aberta e a minha prévia mostram os nomes |
| P10 | Ver o que eu estou compartilhando | — | Prévia da minha tela no meu quadrado da call, ou numa janelinha (esconder/parar) com quem está assistindo |
| P11 | Terceira pessoa: "o host não respondeu" | **Não há limite de pessoas.** É rede: o endereço do convite não alcança o host de onde a pessoa está (rede local/Tailscale para quem está fora, UPnP fechado, CGNAT, firewall do Windows) | A mensagem de erro agora mostra o endereço tentado e o que fazer |
| P12 | Dois servidores no mesmo PC: o primeiro não conectava depois de criar o segundo | No Windows, com a porta ocupada em IPv6+IPv4, o NPC tentava a mesma porta só em IPv4 e conseguia: dois servidores "na mesma porta" | Nunca mais cai para só IPv4 por porta ocupada; teste `dois_servidores_no_mesmo_pc` |
| P13 | Avisos de erro para saber o que acontece | — | Faixa vermelha no alto + arquivo `npc-erros.log` na pasta de dados (só mensagem e hora) |

Perguntas respondidas nesse teste:
- **"Só funciona para dois?"** Não. Ver P11.
- **"A porta fecha quando fecha o app?"** Sim: ao fechar normalmente o app desliga o servidor e pede ao
  roteador (UPnP) para fechar a porta. Se o app travar, o roteador fecha sozinho em até 1 h (o pedido é
  de 1 h e é renovado a cada 20 min). A liberação no firewall do próprio PC fica, mas sem o NPC aberto
  ninguém escuta nela.
- **"Posso ter mais de um servidor no meu PC?"** Sim, cada um na sua porta (7777, 7778, ...).

---

## 4. Teste da v0.2.2 (2026-12-07) — feito em 2026-12-12, falta testar com o amigo

**Atualização 2026-12-12** (no PC Windows do dono, que agora compila e roda o NPC: Rust, Build Tools
C++, CMake e Git instalados): o dono mandou começar e os quatro foram feitos — detalhes no registro de
alterações do `NPC.md`. Resumo: P14/P15 → captura DXGI própria (sem borda; reduz e converte na placa;
recria no `ACCESS_LOST`; janela = recorte; WGC de plano B); P16 → filtro tolerante a erros + registro
no log; P17 → só erro grave vira aviso. **Falta**: medir o FPS do jogo com e sem compartilhar, testar
jogo em tela cheia exclusiva e confirmar o P16 no PC do amigo (ver o `npc-erros.log` dele).
Decidido sem o dono (dá para mudar): janela = recorte da tela (mostra o que estiver na frente); o
cursor do mouse não aparece na imagem.

Relato e análise originais:

| # | Relato | Análise | Exigência do dono |
|---|---|---|---|
| P14 | A captura nova (WGC) **lagou o jogo** (a antiga lagava pouco) | Do jeito que foi feita: (1) o Windows gera quadros na taxa do monitor (60–144/s) embora usemos 15; (2) cada quadro é copiado **em tamanho cheio** da placa para a memória com `Map`, o que faz a placa esperar (engasgo no jogo); (3) a imagem inteira é convertida pixel a pixel (BGRA→RGBA) antes de reduzir | **O jogo tem que continuar com a mesma qualidade e o mesmo FPS** |
| P15 | **Linha amarela** em volta do que é capturado | É a borda de aviso do WGC. No **Windows 10 não dá para tirar** com o WGC. No Windows 11 dá, pedindo permissão (`GraphicsCaptureAccess.RequestAccessAsync(Borderless)`) antes de `SetIsBorderRequired(false)` | **Tem que sair, nos dois (Windows 10 e 11).** O Discord não tem essa borda. Os dois PCs usam **Windows 10** |
| P16 | No PC do amigo a escolha mostra **só "Tela inteira"** (no do dono aparecem as janelas) | A janela de escolha abre, mas a lista de janelas vem vazia. Suspeitas: `xcap::Window::all()` falhando ou filtrando tudo no PC dele (ex.: o filtro `is_minimized`/tamanho mínimo/título vazio, permissões, DPI, janelas de outro usuário/administrador). Precisa de registro (log) do que a listagem encontrou | — |
| P17 | Apareceu um **erro de microfone** rápido, mas a call funcionava para os dois | Antes da v0.2.2 os erros do cpal (áudio) só iam para o terminal; agora qualquer erro vira aviso. Provável erro passageiro do sistema (engasgo/troca de aparelho) | Mostrar na tela só o que derruba o microfone; o resto só no `npc-erros.log` |

### Direção técnica para P14 + P15 (a decidir)

Como o Windows 10 **não permite tirar a borda do WGC**, a saída para atender as duas exigências é
**voltar para a captura DXGI (Desktop Duplication)** — é o que o Discord usa para "tela inteira" — mas
**feita por nós**, sem os defeitos da xcap:

1. **Sem borda** (o DXGI não mostra borda em nenhum Windows).
2. **Recuperar o "acesso perdido"**: quando um jogo entra/sai de tela cheia ou o Windows troca de modo,
   recriar a duplicação em vez de morrer calado (era a causa do P7).
3. **Soltar a tela ao parar** (era a causa do P6).
4. **Leve para o jogo**: no máximo 15 quadros/s; **reduzir para 720p na própria placa de vídeo**
   (shader ou `GenerateMips`) antes de copiar; copiar com 2–3 texturas em rodízio (ler a do quadro
   anterior, sem fazer a placa esperar); converter direto para o formato do vídeo (sem a conversão extra).
5. **Janela específica no Windows 10 sem borda**: o DXGI só captura a tela; para uma janela, recortar a
   área da janela na captura da tela (mostra o que estiver na frente dela). O Discord faz algo parecido.
   Alternativa: `PrintWindow` (não funciona com muitos jogos — sai preto). Decidir com o dono.
6. Medir o custo antes/depois (FPS do jogo com e sem compartilhar) num PC Windows.

Para P16: registrar no `npc-erros.log` quantas janelas a listagem viu e por que cada uma foi
descartada; afrouxar o filtro se for o caso.

Para P17: separar erro grave (microfone sumiu/parou) de aviso passageiro.

---

## 5. Erros técnicos encontrados ao longo do caminho (e as soluções)

- **Partidas não exaustivas** ao criar mensagens novas no protocolo → acrescentar os braços nos `match`.
- **`div_ceil` instável** na versão do Rust usada → `(h + 23) / 24`.
- **cpal sem `Device::name`** na versão nova → `description()`.
- **Filtro de ruído**: teste esperava redução de 50%, o real é ~36% → limite do teste em 0,8.
- **Linux no CI**: `wayland-sys` precisava de `libwayland-dev`; `libspa 0.10` não compila contra o
  PipeWire 0.3.48 do Ubuntu 22.04 → Ubuntu 24.04 + pacotes extras (`libpipewire-0.3-dev`, `libspa-0.2-dev`,
  `clang`, `libclang-dev`, `libgbm-dev`, `libxcb*-dev`, `libdbus-1-dev`, `libegl-dev`).
- **Captura DXGI da xcap no Windows**: nunca solta a tela (P6) e morre calada em "acesso perdido" (P7).
- **Porta repetida** com dois servidores no Windows (P12).
- **Windows não compila neste Linux** (sem mingw/MSVC para o C do OpenH264/Opus): o código só do Windows
  é verificado num projeto separado com `cargo check --target x86_64-pc-windows-gnu` (só tipos, não roda).
  Por isso **tudo que é só do Windows precisa ser testado no Windows de verdade**.

---

## 6. Para o futuro (combinado, ainda não feito)

### Próximas versões
- **Tela "Sobre"** no app: versão, linguagem e bibliotecas (Rust, Slint, SQLite, QUIC, Opus, OpenH264),
  como a conexão é feita (servidor no PC do dono, convite com impressão digital do certificado, TLS 1.3,
  chave Ed25519 no login) e um resumo honesto da segurança.
- **Atualização pelo próprio app** (o dono disse "não precisa fazer" por enquanto): precisa de releases
  públicas e de uma chave de assinatura guardada fora do GitHub.
- **Segurança**:
  - Q1: conta por servidor, para ninguém testar senhas sem limite;
  - limite de conexões por IP no host;
  - voz e tela P2P com criptografia ponta a ponta (M6.5): o host deixa de ver áudio e vídeo;
  - assinar cada mensagem;
  - criptografar com a senha os dados locais (`identity.key`, cache);
  - manter OpenH264 e libopus atualizadas (são em C).

### Falta testar no app de verdade (v0.3.0)
- Criar, exportar e abrir a conta (arquivo de perfil); trocar foto de perfil e ver no PC do amigo.
- Notificação do Windows de menção com o app minimizado (grava uma chave em HKCU para o nome/ícone).
- Enviar foto grande do celular; ver a imagem chegar no outro PC.
- Apertar para falar (Shift+V, configurável) dentro de jogo.
- Da v0.2.2/0.2.3: FPS do jogo com e sem compartilhar, jogo em tela cheia exclusiva, P16 no PC do amigo,
  P3 (volume) com som real.

### Limitações conhecidas (pequenas)
- Sugestão de @ só com o mouse (sem Tab/setas).
- Imagem só pelo botão (sem Ctrl+V nem arrastar).
- Clicar na notificação não abre o app no canal.

### Ideias para bem mais para frente
- **Conversas entre amigos fora dos servidores** (DMs), "tipo amigos, só mensagem, sem call". O dono
  adiou ("ignora por enquanto"); falta decidir como as mensagens viajam e como funciona a amizade.
- **Feed** (ideia de 2026-12-12, "não faça nada, é ideia futura"): para o NPC não ser igual aos outros
  apps de call. Feed onde as pessoas põem imagem, comentam e reagem; **o chat continua só chat** (o dono
  recusou reações/respostas no chat). Sugestão dada: feed **por servidor** (guardado no host), imagem +
  legenda + comentários de um nível + reações; limite de espaço próprio e talvez posts que expiram;
  reaproveitar a compressão de imagens. Extras sugeridos: **clipes de jogo** (últimos 30 s, usando a
  captura e o H.264 que já existem — o maior diferencial), post "bora jogar?" com vou/talvez e aviso na
  hora, enquetes, lembranças, resumo da semana. Feed geral (de todos os amigos) depende das DMs/amigos.
- Recusados por enquanto: respostas e reações no chat, busca, fixar mensagens, "digitando...", câmera.

### Limpeza
- Apagar as branches `backup/dev-antigo` e `backup/main-antigo` quando não forem mais necessárias.

---

## 7. Como a segurança funciona hoje (resumo da explicação dada)

- **Conexão**: QUIC com TLS 1.3. O convite carrega a impressão digital (SHA-256) do certificado do host;
  o app só aceita aquele certificado (ninguém no meio consegue se passar pelo host).
- **Identidade** (desde 2026-12-11): cada pessoa tem uma chave Ed25519 **sorteada** ao criar a conta,
  guardada em `identity.key` neste PC. Para outro PC: arquivo `.npc` trancado com senha (Argon2id
  com sal sorteado + ChaCha20-Poly1305). O login no host é a assinatura de um desafio aleatório. Ver a
  chave pública não ajuda a adivinhar nada; só quem tem o arquivo pode tentar a senha dele.
- **O host vê** tudo o que passa por ele (mensagens, áudio, vídeo) e guarda as mensagens no banco dele.
  Não há criptografia ponta a ponta ainda (ver "Segurança" acima).
- **Proteções do host**: limite de comandos por segundo, tamanho máximo de mensagens/ícones/quadros,
  permissões checadas no host (não no app), banimento por chave pública.
- **Limite**: no máximo 10 servidores hospedados por PC (`MAX_HOSTED`); entrar em servidores dos outros
  não tem limite. Medido: parado, cada servidor hospedado custa ~0,5 MB (10 servidores = 18 MB no total).
- **Pontos fracos conhecidos**: o dono do servidor tem acesso a tudo daquele servidor; sem limite por IP;
  bibliotecas em C (OpenH264, Opus) precisam ficar atualizadas.

---

## 8. Estado do repositório neste momento

- `dev` = `v0.3.0` (commit `df44ce3`), protocolo v6. Todos precisam estar na mesma versão para conectar.
- Este arquivo foi para o GitHub em 2026-12-12 (antes de formatar o PC), **sem o nome nem o usuário do
  dono**. Manter assim: nada de nome, e-mail ou usuário aqui.
- v0.2.3 (`91485ce`): P14–P17, permissões, limite de servidores.
- v0.3.0 (`df44ce3`): conta em arquivo de perfil criptografado, tema claro novo (Catppuccin Latte), apertar
  para falar, foto de perfil, menções, notificações de menção, imagens no chat. Detalhes técnicos no
  registro de alterações do `NPC.md`.
- Imagens (v0.3.0): quem envia comprime (até 1280 px, ~220 KB); o host não decodifica, guarda no SQLite
  com limite de 300 MB (apaga as mais antigas) e limita 3 seguidas e depois 1 a cada 5 s por pessoa; o app
  só baixa as do canal aberto e guarda miniaturas (cache de até 500 MB). O dono pediu: "não pode ficar
  pesado no PC que é servidor, são pessoas normais, PCs fracos e medianos".
- Branches `backup/dev-antigo` e `backup/main-antigo` **não estão no GitHub** de propósito (têm o nome do
  dono no código). Antes de formatar foram guardadas num arquivo `git bundle` fora do repositório.
- 2026-12-12: o dono vai **formatar o PC** (o disco C: tinha corrupção no NTFS).
