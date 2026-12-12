# NPC — Node Private Chat

Alternativa privada ao Discord, feita para rodar **leve**, ao lado de jogos, num PC modesto.
**Sem servidor central:** cada servidor do NPC roda na máquina de quem o criou.

---

## 1. Princípios do projeto

1. **App nativo e leve.** Nada de navegador nem Electron. Meta: menos de 80 MB de RAM e CPU perto de 0% em idle.
2. **Descentralizado.** O desenvolvedor não hospeda nada. Cada dono de servidor hospeda o próprio servidor e é responsável pelo conteúdo dele (modelo TeamSpeak/Mumble).
3. **Privado.** Conexões sempre cifradas e sem contas centrais.
4. **Grupo pequeno.** Foco em amigos (dezenas de usuários por servidor).
5. **Simples antes de completo.** Primeiro o MVP, o resto depois.

---

## 2. Decisões técnicas

> Status: ✅ decidido · 🟡 proposto (aguardando confirmação) · ❌ descartado

| # | Tema | Decisão | Status |
|---|------|---------|--------|
| D1 | Cliente no navegador / Electron / Tauri | Pesado demais para jogar ao mesmo tempo | ❌ |
| D2 | Linguagem (cliente + servidor) | **Rust** | ✅ |
| D3 | Interface gráfica | **Slint** | ✅ |
| D4 | Banco de dados | **SQLite** (via `sqlx`) no host; SQLite local no cliente como cache | ✅ |
| D5 | Modelo de hospedagem | Servidor roda **na máquina do dono** (embutido no app ou como binário headless) | ✅ |
| D6 | Transporte cliente ↔ host | **QUIC** (`quinn`): conexão UDP cifrada (TLS 1.3) para texto, presença e sinalização da voz. Um stream bidirecional de controle, frames `[u32 tamanho][postcard]` | ✅ |
| D7 | Voz | **P2P mesh** entre os participantes, com **Opus**. O host não participa do áudio. | ✅ |
| D8 | Fallback de voz | Se um par não conseguir P2P direto, **só aquele par** passa pelo host (relay). coturn descartado. | ✅ |
| D14 | Compartilhamento de tela (futuro) | Mesma conexão P2P da voz. **H.264 com encoder de hardware** (VAAPI/NVENC/QSV, incluindo GPUs **integradas**), codificado uma vez e enviado a cada espectador. Captura via PipeWire (Wayland) ou X11. Padrão 720p30 / ~1,5 Mbps, até ~4 espectadores. Sem encoder de hardware: fallback para 720p15 em software. | 🟡 |
| D13 | Biblioteca de voz P2P | **`str0m`** (WebRTC nativo em Rust, sem navegador): ICE + DTLS-SRTP. O host também faz o papel de servidor STUN. | 🟡 |
| D9 | Arquivos e imagens | Salvos no **disco** do host (pasta `uploads/`), e o banco guarda só o caminho e os metadados. Limite de tamanho, imagens convertidas para WebP. Texto: ~300 bytes por mensagem. | 🟡 |
| D10 | Identidade | **Chave Ed25519 sorteada** ao criar a conta (o usuário é só um apelido local). Criar conta pede usuário + senha; o **arquivo de perfil** `.npc` (trancado com a senha) é criado na hora e exportado para Downloads pelo botão "Exportar" (`Argon2id(senha, sal sorteado)`, 64 MiB, 3 passadas + ChaCha20-Poly1305), com nome, cor, bio e os servidores dos outros. Senha: mínimo 10 caracteres, com letra, número e símbolo. Login no host por desafio assinado. Decisão de 2026-12-11 (antes: chave calculada de usuário + senha, ver Q1). | ✅ |
| D11 | Alcançabilidade do host | IPv6 direto → abertura automática de porta (UPnP/NAT-PMP) → redirecionamento manual → (futuro) hole punching | 🟡 |
| D12 | Segurança da conexão | Certificado autoassinado do host, com **fingerprint SHA-256 embutido no convite** (sem precisar de domínio nem CA). A assinatura de login inclui esse fingerprint, para não poder ser reaproveitada em outro host. | ✅ |

### D2/D3/D4 — Rust + Slint + SQLite
- **Rust:** sem garbage collector, ótimo para áudio (`cpal` + `opus`), executável único, mesma linguagem no cliente e no host.
- **Slint:** interface nativa que só redesenha quando algo muda, então não disputa a GPU com o jogo.
- **SQLite:** um arquivo só, zero configuração, ideal para rodar no PC do dono.

### D5 — Servidor na máquina do dono
- Clicar em "Criar servidor" no app inicia um **host embutido** em segundo plano.
- Também haverá um binário **`npc-host` headless** (sem interface), para quem quiser deixar ligado 24/7 num Raspberry Pi ou numa VPS própria.
- Consequência: **o servidor só fica online enquanto a máquina do dono estiver ligada.**
- O desenvolvedor do NPC não armazena nem trafega nenhum conteúdo.

### D6 — QUIC para o texto
- Cada cliente abre uma conexão QUIC com o host: mensagens, presença e a sinalização das chamadas.
- É UDP cifrado (TLS 1.3) e funciona bem com NAT.

### D7/D8/D13 — Voz P2P mesh (decidido)
**Motivo:** a qualidade da chamada não pode depender de o PC ou a internet do dono serem fracos. O host só apresenta os participantes uns aos outros e sai do caminho.
- Cada participante envia o próprio áudio direto para os outros (N − 1 streams).
- Custo por pessoa numa sala de 8: upload de ~7 × 40 kbps = **~280 kbps**, e decodificar 7 streams Opus (CPU irrisória).
- O dono do servidor **nem precisa estar na chamada**, e o PC dele não processa áudio.
- **Criptografia ponta a ponta** (DTLS-SRTP): nem o host ouve o áudio.
- **Conexão:** o host troca os endereços dos participantes (sinalização + STUN), e eles fazem hole punching UDP entre si.
- **Fallback:** se um par específico não conseguir conexão direta (CGNAT dos dois lados, por exemplo), só esse par passa pelo host. O resto continua direto.
- **Limite:** salas de voz com até ~8 a 10 pessoas. Vídeo e tela, no futuro, com menos pessoas.
- Ponto de atenção: em P2P, cada participante vê o IP dos outros na chamada.

### D10 — Identidade sem servidor central
- Na primeira execução, o app gera um par de chaves. A chave pública é a "conta".
- Ao entrar num servidor, o cliente prova que tem a chave (desafio assinado). Não há senha para vazar.
- **Recuperação:** só pelo arquivo de perfil. O app avisa para salvar o arquivo (aviso ao entrar, no Perfil e ao sair da conta) até a cópia ser feita. Perdeu o PC sem o arquivo = perdeu a conta. *(As 12 palavras foram descartadas: ninguém guardaria. Usuário + senha foi descartado porque qualquer membro podia testar senhas a partir da chave pública.)*
- Nome e avatar são enviados para cada servidor em que o usuário entra.

### D11 — Como os amigos alcançam o host
| Situação da rede do dono | Solução |
|---|---|
| Tem IPv6 (comum no Brasil hoje) | Conexão direta, sem configurar nada |
| IPv4 com roteador que aceita UPnP | O app abre a porta sozinho |
| IPv4 sem UPnP | Redirecionamento manual de porta no roteador |
| **CGNAT** (comum em operadoras brasileiras) | Só IPv6, uma VPN mesh (Tailscale/ZeroTier) ou, no futuro, um serviço opcional de rendezvous |

> **Máquina de desenvolvimento (2026-11-30):** sem IPv6 público, mas com Tailscale ativo. O host deve aceitar conexões em qualquer interface, incluindo a do Tailscale (`100.x`), para os testes iniciais.

### D12 — Convite
Formato proposto: `npc://<endereço>:<porta>/<código>#<fingerprint-do-host>`
- O fingerprint garante que você está falando com o host certo (evita ataque man-in-the-middle) sem precisar de domínio nem certificado pago.

### Arquitetura
```
   PC do dono do servidor
  ┌──────────────────────────────┐
  │  App NPC (cliente Slint)     │
  │      +                       │
  │  Host NPC embutido           │
  │   - QUIC (texto + sinalização)│
  │   - STUN                     │
  │   - SQLite                   │
  │   - uploads/                 │
  └───▲───────────▲──────────▲───┘
      │ QUIC      │ QUIC     │ QUIC     (texto)
  ┌───┴────┐  ┌───┴────┐ ┌───┴────┐
  │Amigo A │◄►│Amigo B │◄►│Amigo C │    (voz P2P direta)
  └───▲────┘  └────────┘ └───▲────┘
      └──────────────────────┘
```
Um cliente pode estar conectado a **vários hosts** ao mesmo tempo (a lista de servidores na lateral, como no Discord).

---

## 3. Banco de dados

> Convenções: IDs são `INTEGER` autoincremento (cada host tem o próprio banco, então não há conflito). Datas são `INTEGER` em Unix milissegundos. Chaves públicas são `BLOB` de 32 bytes.

### 3.1 Host (`npc-host.db`), um banco por servidor ✅

#### P0 (MVP)
| Tabela | Para que serve | Colunas principais |
|---|---|---|
| `server_info` | Dados do servidor (uma linha só) | `name`, `description`, `icon_path`, `owner_public_key`, `created_at` |
| `users` | Membros que já entraram | `id`, `public_key` (único), `display_name`, `avatar_path`, `joined_at`, `last_seen_at` |
| `channels` | Canais de texto e voz | `id`, `name`, `kind` (`text`/`voice`), `position`, `created_at` |
| `messages` | Mensagens dos canais | `id`, `channel_id`, `author_id`, `content`, `created_at`, `edited_at`, `deleted_at` |
| `invites` | Convites `npc://` | `code`, `created_by`, `created_at`, `expires_at`, `max_uses`, `uses` |
| `bans` | Usuários banidos | `public_key`, `banned_by`, `reason`, `created_at` |
| `read_states` | Onde cada um parou de ler (contador de não lidas) | `user_id`, `channel_id`, `last_read_message_id` |

Observações:
- `messages.deleted_at`: ao apagar, o `content` vira `NULL` (o texto some de verdade), mas a linha fica para os clientes saberem que precisam apagar do cache.
- `bans` usa `public_key`, não `user_id`, para impedir que a pessoa volte e crie outro cadastro com a mesma chave.
- Índice essencial: `messages(channel_id, id)`, para carregar o histórico de um canal rápido.

#### P1
| Tabela | Para que serve |
|---|---|
| `categories` | Agrupar canais (`channels.category_id`) |
| `roles` | Cargos: nome, cor, posição, permissões (bitmask) |
| `user_roles` | Quais cargos cada usuário tem |
| `channel_overrides` | Permissão por canal (canais privados) |
| `attachments` | Arquivos de uma mensagem: `message_id`, `file_path`, `mime`, `size`, `width`, `height` |
| `reactions` | `message_id`, `user_id`, `emoji` |
| `dm_channels` / `dm_members` | DMs 1:1 e em grupo entre membros do servidor |
| `messages.reply_to_id` | Coluna nova para respostas (reply) |

#### P2
`pins`, `custom_emojis`, `audit_log`, `threads`, `webhooks`, e busca de texto completo (FTS5 do SQLite).

### 3.2 Cliente, cache local ✅

> **Decisão do M4:** o cliente **não** usa SQLite. O host é a fonte da verdade e, ao conectar, manda o histórico de novo; o cliente só precisa mostrar o último estado enquanto conecta ou com o host desligado. Por isso o cache é um arquivo pequeno por servidor (`cache/<usuário>/<fingerprint>.bin`, postcard, permissão 600) com nome, canais, membros e as **últimas 100 mensagens de cada canal**. É salvo a cada 30 s (se mudou) e ao fechar o app. Ao conectar, cada canal do cache é substituído pelo histórico novo do host (assim mensagens apagadas offline somem). Mantém o app leve (sem um segundo banco). A lista de servidores fica em `servers-<usuário>.json`.
>
> A tabela abaixo era o plano original; fica como referência se um dia o cache precisar de busca.

| Tabela | Prioridade | Para que serve |
|---|---|---|
| `servers` | P0 | Hosts que eu conheço: `address`, `port`, `fingerprint`, `name`, `my_user_id`, `position` |
| `cached_channels` | P0 | Lista de canais de cada servidor, para abrir o app rápido |
| `cached_messages` | P0 | Últimas mensagens de cada canal (histórico offline) |
| `settings` | P0 | Preferências (chave/valor): dispositivo de áudio, tema etc. |
| `user_volumes` | P1 | Volume por usuário nas chamadas |

> A **chave privada** da identidade **não** fica no banco: ela fica num arquivo separado com permissão `600` (`~/.local/share/npc/identity.key`).

---

## 3.5 Interface (cliente)

Baseada no layout de referência (2026-11-30, `docs/design/`): barra superior (logo + avatar), lateral esquerda (servidores ou canais, com "Servidores" e "Sair" no rodapé), chat no centro e painel direito (membros e opções, ou a call com os tiles e os controles).

| Tela | Status |
|---|---|
| Início: lista de servidores, criar e entrar com convite | ✅ mock |
| Servidor: canais de texto e voz, chat, membros, opções | ✅ mock |
| Call: tiles 2×2, quem está falando, mutar, ensurdecer, tela, sair | ✅ mock (voz simulada) |
| Entrada (criar conta ou abrir arquivo de perfil) e Perfil: nome, bio, status, cor, conta (@usuário, fingerprint, sair da conta), tema, opções de voz | ✅ |
| Diálogos: criar servidor, entrar com convite | ✅ mock |

- **Temas:** Sistema / Escuro (**Tokyo Night**) / Claro (**Tokyo Night Day**). As cores ficam em `crates/npc-client/ui/theme.slint`.
- **Código:** `crates/npc-client/ui/*.slint` (interface), `crates/npc-client/src/main.rs` (eventos) e `crates/npc-client/src/mock.rs` (dados de exemplo).
- **Rodar:** `cargo run -p npc-client` (use `--release` para medir o consumo real).
- **Dev:** `NPC_DEMO=server,voice,profile,light` abre a interface num estado específico; `NPC_SNAPSHOT=arquivo.ppm` renderiza fora da tela, sem abrir janela.
- **Versão:** Slint fixado em `~1.18` (a 1.19 exige Rust 1.95; o sistema tem 1.92).

## 3.6 Host (servidor) — como usar

```
cargo build --release -p npc-host
./target/release/npc-host init --name "Os Brabos" --description "Jogatina"   # você vira o dono
./target/release/npc-host run                                               # porta 7777 (UDP)
./target/release/npc-host invite --uses 5 --hours 24                        # gera npc://...
./target/release/npc-host info
```
- Pasta: `~/.local/share/npc/host/` (permissão 700): `host.db`, `host.crt`, `host.key` (600).
- O convite usa sozinho o melhor endereço: Tailscale (`100.x`) → IPv6 global → IP da rede local. Para trocar: `--address`.
- Regras do host: o dono entra sem convite; um membro antigo volta sem convite; convites expiram e se esgotam; banidos são recusados mesmo com convite; só o autor edita; autor ou dono apagam; limite de 10 comandos de uma vez, recarregando 5 por segundo.
- Consumo medido (release, parado): **~9,6 MB de RAM**, ~0% de CPU, binário de 8 MB.
- Testes: `cargo test --workspace` (12 testes, incluindo ponta a ponta com QUIC real).

---

## 4. Funcionalidades

> Prioridade: **P0** = MVP · **P1** = logo depois · **P2** = futuro

### Identidade
- [x] P0: gerar identidade local (par de chaves sorteado) ao criar a conta
- [x] P0: perfil (nome de exibição, cor, bio, status) · avatar com foto ainda não
- [x] P0: arquivo de perfil com senha (leva a conta para outro PC)
- [ ] P1: status (online, ausente, não perturbe, invisível)
- [ ] P2: status personalizado e apelido por servidor

### Servidores (host)
- [x] P0: criar servidor (inicia o host embutido; o dono entra direto, sem convite)
- [x] P0: convites por link `npc://` (expiração 1 dia / 7 dias / nunca; limite de usos só no protocolo)
- [x] P0: entrar em servidores de outras pessoas, com vários ao mesmo tempo
- [x] P0: apagar servidor (só o dono, no PC que hospeda)
- [x] P0: lista de membros, kick e ban (dono; desbanir em "Banidos")
- [x] P0: abertura automática de porta (UPnP) e suporte a IPv6 · NAT-PMP/PCP ainda não
- [x] P1: binário `npc-host` headless (24/7)
- [ ] P1: categorias de canais
- [ ] P2: hole punching / rendezvous opcional (para CGNAT)

### Canais
- [x] P0: canais de texto
- [x] P1: canais de voz (relay pelo host)
- [ ] P1: canais privados (permissão por canal)
- [ ] P2: threads, fórum, anúncios

### Mensagens
- [x] P0: enviar e receber em tempo real
- [x] P0: histórico com paginação e cache local
- [x] P0: editar e apagar (editar: só as minhas; apagar: as minhas, ou qualquer uma se eu for o dono)
- [ ] P1: markdown, upload de arquivos e imagens, menções, reações, reply, "digitando..."
- [ ] P2: preview de links, mensagens fixadas, busca, emojis personalizados

### DMs e amigos
- [ ] P1: DM 1:1 entre membros de um mesmo servidor (passa pelo host em comum)
- [ ] P2: DM direta P2P entre amigos, sistema de amigos e bloqueio

### Voz e vídeo
- [x] P1: voz em canal (Opus, pelo host) · P2P mesh no M6.5
- [x] P1: mutar, ensurdecer, volume por usuário · push-to-talk ainda não
- [x] P2: supressão de ruído e compartilhamento de tela · vídeo da câmera ainda não

### Cargos e permissões
- [x] P0: dono do servidor e permissões básicas
- [x] P1: cargos com permissões, cor e hierarquia (só o dono modera a moderação)

### Notificações
- [x] P0: contador de não lidas
- [ ] P1: notificação nativa do sistema, silenciar canal · silenciar servidor ✅

### Moderação
- [x] P1: kick e ban (com motivo) e **silenciar** (1h / 6h / 12h), pelo menu ⋯ do membro
- [ ] P2: log de auditoria, automod, slow mode

### Integrações
- [ ] P2: webhooks, bots, comandos de barra (/)

### Plataformas
- [x] P0: desktop Linux (AppImage e .tar.gz)
- [x] P1: desktop Windows
- [ ] P2: mobile

---

## 4.5 Roteiro (marcos)

| Marco | Entrega | Status |
|---|---|---|
| M0 | Interface com dados de exemplo (início, servidor, call, perfil, temas) | ✅ |
| M1 | `npc-common`: identidade Ed25519 a partir de usuário + senha, tela de login, protocolo | ✅ |
| M2 | `npc-host`: servidor QUIC + SQLite (tabelas P0), rodando sozinho no terminal | ✅ |
| M3 | Cliente conecta no host: convite `npc://`, login por chave, enviar e receber texto em tempo real, histórico, membros e presença, não lidas, reconexão automática, sair do servidor | ✅ (falta teste manual entre 2 PCs) |
| M4 | "Criar servidor" no app inicia o host embutido; convites pelo app; cache local; editar e apagar pela interface | ✅ |
| M5 | Membros e presença reais, kick e ban, UPnP para abrir porta | ✅ (UPnP falta testar no roteador real) |
| M6 | Voz em canal: microfone real, Opus, mutar, ensurdecer, quem está falando. **Etapa 1: o áudio passa pelo host** (o "fallback" da D8) | ✅ (falta testar com som real entre 2 PCs) |
| M6.5 | Voz **P2P direta** entre os participantes (`str0m`, hole punching) com criptografia ponta a ponta; o host vira só o plano B. Push-to-talk, volume por pessoa, escolher microfone | ⏳ próximo |
| M7 | Build para Windows | ✅ (exe testado no v0.2.0); Linux (AppImage) quebrou no v0.2.0, ver pendências |

### Pendências (teste do v0.2.0, 2026-12-06)

| # | Problema | Provável causa / ideia de correção | Status |
|---|---|---|---|
| P1 | Build do **Linux** falhou no GitHub Actions (o do Windows funcionou) | Novas bibliotecas da captura de tela (`pipewire`, `xcb`, `gbm`); o Ubuntu 22.04 do Actions tem PipeWire 0.3.48. Ver o log do erro; provável: compilar o Linux no Ubuntu 24.04 | ✅ Linux compila no Ubuntu 24.04 (testado num contêiner; o 22.04 falha nos tipos do PipeWire) |
| P2 | Assistindo uma tela, clicar num **canal de texto** não mostra o chat | Ao abrir um canal de texto, mostrar o chat e minimizar a transmissão (continuar assistindo numa janelinha, como a call minimizada) | ✅ Abrir um canal de texto mostra o chat e manda a tela para uma janelinha no canto (ampliar ou parar) |
| P3 | **Vozes muito baixas**, mesmo em 200% | Investigar: nível do microfone no Windows, o filtro de ruído baixando o volume, o mixer/limite de 2×. Ideia: controle automático de ganho (AGC) no envio e volume até 300–400% | 🔄 Ajuste automático de volume no envio (até 8×, sem estourar) e limitador suave no mixer; falta confirmar com som real |
| P4 | Compartilhar no **Windows** não pergunta o quê: vai direto a tela principal | Janela própria de escolha (telas e janelas abertas, com miniatura) usando `xcap::Monitor::all` / `xcap::Window::all`; no Linux continua a janela do sistema | ✅ Janela própria de escolha (telas e janelas, com miniatura) no Windows e no X11; janela é capturada mesmo com outra na frente |
| P5 | Botão **Assistir** pisca com o mouse em cima | Ele só aparece com o mouse sobre o quadrado; ao passar para o botão, o quadrado "perde" o mouse e o botão some. Mostrar também enquanto o mouse estiver no próprio botão | ✅ O botão também conta o mouse em cima dele |
| P6 | Só dá para **compartilhar uma vez**; nas seguintes aparece um erro | Provável: a captura anterior ainda não foi liberada quando a nova começa (DXGI no Windows). Esperar a thread antiga terminar antes de abrir outra; anotar o texto do erro | 🔄 Captura do Windows trocada pelo Windows Graphics Capture (P7): cada compartilhamento abre e fecha a sua sessão; falta confirmar no Windows |

### Pendências (teste do v0.2.1, 2026-12-06)

| # | Problema | Causa / correção | Status |
|---|---|---|---|
| P7 | Amigo compartilhou um **jogo** e a imagem ficou como se o jogo estivesse minimizado | A captura DXGI da `xcap` morre calada quando o jogo entra em tela cheia (erro "acesso perdido"): a última imagem (a área de trabalho) fica congelada. Também só manda quadro quando algo muda, então quem começa a assistir uma tela parada não via nada | 🔄 Windows usa o **Windows Graphics Capture** (o do OBS/Barra de Jogo) para telas e janelas, inclusive jogos; tela parada reenvia o último quadro a cada 1 s; aviso se a captura não mandar imagem em 5 s e, para quem assiste, se nada chegar em 8 s. Falta testar no Windows |
| P8 | Amigo não viu a **escolha de tela/janela** | A janela de escolha existe no v0.2.1 (Windows/X11); provável que ele estivesse no v0.2.0. No Wayland quem escolhe é a janela do sistema | ❓ Confirmar a versão do amigo |
| P9 | Mostrar **quem está assistindo** | **Protocolo v5**: cada pessoa na call informa de quem está assistindo a tela | ✅ Quadrado da call mostra 👁 e quantos; a tela aberta e a minha prévia mostram os nomes |
| P10 | Ver **o que eu estou compartilhando** | Prévia pequena gerada na captura (até 616 px, 4 por segundo) | ✅ Com a call aberta, a prévia aparece no meu quadrado; com a call minimizada, numa janelinha (esconder/parar), com quem está assistindo |
| P11 | Terceira pessoa: "o host não respondeu" | Não há limite de pessoas. Quase sempre é rede: o endereço do convite não alcança o host de onde a pessoa está (rede local/Tailscale para quem está fora, UPnP fechado, CGNAT, firewall do Windows) | ✅ O erro agora mostra o endereço tentado e o que fazer; ❓ falta saber qual endereço foi usado |
| P12 | Dois servidores no mesmo PC: o primeiro **não conectava** depois de criar o segundo | No Windows, quando a porta estava ocupada em IPv6+IPv4, o NPC tentava a mesma porta só em IPv4 e conseguia: os dois servidores ficavam "na mesma porta" e o 127.0.0.1 caía no servidor errado | ✅ Nunca cai mais para só IPv4 por causa de porta ocupada; teste com dois servidores no mesmo PC. ❓ Confirmar em que sistema aconteceu |
| P13 | **Avisos de erro** para saber o que está acontecendo | Faixa vermelha no alto (some sozinha ou com um clique) e registro em `npc-erros.log` na pasta de dados (só a mensagem e a hora) | ✅ Conexão que cai/não conecta (com o endereço), erros do host, da call, do microfone/alto-falante, da captura e do vídeo |

### Próximas versões

- **Tela "Sobre"** no app: versão, linguagem e bibliotecas (Rust, Slint, SQLite, QUIC, Opus, OpenH264), como a conexão é feita (servidor no PC do dono, convite com impressão digital, TLS 1.3, chave Ed25519 no login) e um resumo honesto da segurança: o que está protegido, o que o dono do servidor consegue ver e os pontos fracos conhecidos.
- **Atualização pelo próprio app**: avisa que há versão nova, baixa, confere a assinatura e reinicia. Precisa de releases públicas (repositório público só para os executáveis, ou o projeto público) e de uma chave de assinatura guardada fora do GitHub.
- **Segurança** (da análise de 2026-12-06):
  - decidir a Q1 (conta por servidor, para ninguém conseguir testar senhas sem limite);
  - limite de conexões por IP no host (ajuda contra quem tenta derrubar o servidor);
  - voz e tela P2P com criptografia ponta a ponta (M6.5): o host deixa de ver o áudio e o vídeo;
  - assinar cada mensagem (um host modificado não consegue inventar mensagens em nome de outros);
  - criptografar com a senha os dados guardados no PC (`identity.key`, cache);
  - manter OpenH264 e libopus atualizadas (são em C).

### Ideias para depois (bem mais para frente)

- **Conversas fora dos servidores** (amigos e mensagens diretas): precisa decidir onde as mensagens ficam quando não há um host em comum (P2P direto entre os dois PCs, ou um "servidor pessoal" de cada um). Liga com a Q1 (modelo de conta).
- **Feed estilo rede social**.

---

## 4.6 Questões em aberto

### Q1 — Modelo de conta: chave derivada da senha × conta por servidor
**Status:** adiado (decidir antes de distribuir o NPC para amigos; o mais tardar no M5).

**✅ Decidido em 2026-12-11:** chave sorteada + arquivo de perfil trancado com senha (opção D, ver D10). O texto abaixo é o histórico da discussão.

**Antes (D10 antigo):** a chave privada era calculada a partir de usuário + senha (Argon2id). A chave pública correspondente fica visível para todos os membros dos servidores em que a pessoa entra.

**O problema:** qualquer membro pode copiar a chave pública e testar senhas *offline*, sem limite de tentativas, até achar a que gera a mesma chave. A defesa atual é só a senha forte + o Argon2 lento (~0,27 s e 64 MiB por tentativa). Senhas fracas cairiam.

**Por que não dá para "pôr um salt na chave pública":** a pública é calculada matematicamente a partir da privada. Se viesse de outro cálculo, a assinatura não bateria e ninguém conseguiria entrar.

**Opções avaliadas:**

| Opção | Resistência a adivinhação | Usabilidade | Observação |
|---|---|---|---|
| A. Chave derivada da senha (atual) | ⚠️ Depende da senha | ✅✅ | Uma conta vale para todos os servidores |
| B. Conta por servidor (estilo Minecraft/TeamSpeak/Nextcloud) | ✅ Só o dono do host vê o hash; o host limita as tentativas | ✅✅ | O dono pode resetar a senha. Uma conta por servidor (o app lembra de todas). **Recomendada.** |
| C. Chave sorteada + 12 palavras | ✅✅ Impossível de adivinhar | ⚠️ | Descartada: ninguém guarda 12 palavras |
| D. Chave sorteada + arquivo `.npckey` | ✅✅ | ⚠️ | Precisa levar o arquivo para outro PC |
| E. Chave diferente por servidor (derivada da principal) | ⚠️ Igual à A | ✅✅ | Só ganha privacidade: um servidor não sabe que você está em outro. Pode ser somada à A ou à B. |

**Regra geral:** não dá para ter ao mesmo tempo (1) nada para guardar, (2) entrar de qualquer PC e (3) impossível de adivinhar a senha *offline*, sem um servidor que limite as tentativas. Na opção B, esse papel é do host de cada servidor.

**Impacto de mudar para a B:** nova tabela `accounts` no host (usuário, hash Argon2id, chave do dispositivo), limite de tentativas por usuário e por IP, comando de reset de senha para o dono. QUIC, mensagens e banco continuam iguais.

---

## 5. Registro de alterações

| Data | Alteração |
|------|-----------|
| 2026-11-30 | Projeto criado. Levantamento das funcionalidades do Discord com prioridades. |
| 2026-11-30 | Voz definida como P2P (WebRTC mesh + TURN de fallback). |
| 2026-11-30 | Navegador e Electron descartados (PC fraco, precisa rodar junto com jogos). Proposta: Rust + Slint + SQLite + WebSocket/TLS. |
| 2026-11-30 | Anexos ficam no disco, não no banco (D9). |
| 2026-11-30 | ✅ Confirmados Rust + Slint + SQLite. |
| 2026-11-30 | ✅ Servidor roda na máquina do dono (sem infraestrutura central). Em consequência, propostas: QUIC no lugar do WebSocket, voz com relay pelo host no lugar do WebRTC P2P, identidade por chave Ed25519, convite com fingerprint. coturn descartado. |
| 2026-11-30 | ✅ Voz volta a ser **P2P mesh** (o host fraco não pode estragar a ligação). O host só faz sinalização/STUN e serve de relay apenas para os pares que falharem no P2P. Proposta: `str0m` para o WebRTC nativo. |
| 2026-11-30 | Esquema do banco definido (host + cache do cliente), com prioridades P0/P1/P2. |
| 2026-11-30 | ✅ Esquema do banco aprovado: mensagem apagada remove o texto (fica só o registro), ban por chave pública, chave privada em arquivo separado (600). Layout de referência a caminho. |
| 2026-11-30 | Interface criada em Slint a partir do layout de referência: início, servidor, call, perfil e diálogos, com temas Tokyo Night e Tokyo Night Day. Dados ainda fictícios. |
| 2026-11-30 | App testado e abrindo no PC de desenvolvimento. Roteiro M0–M7 definido. |
| 2026-11-30 | ✅ M1: identidade real (Ed25519, 12 palavras em português, backup `.npckey` com senha), perfil salvo em `profile.conf`. ✅ M2: `npc-host` com QUIC + SQLite, convites, bans, histórico, edição e exclusão, presença e limite de comandos. `server_info.owner_id` virou `owner_public_key`. |
| 2026-11-30 | Projeto reorganizado: código em `crates/`, documentação em `docs/` (este arquivo saiu da raiz), `scripts/snapshots.sh`, `README.md`, dependências centralizadas no workspace, `main.rs` do cliente dividido em módulos. |
| 2026-11-30 | 🔄 **Identidade por usuário + senha** no lugar das 12 palavras e do `.npckey` (decisão do projeto: ninguém guarda 12 palavras). Senha forte obrigatória, Argon2id de 64 MiB. Nova tela de login e "Sair desta conta". `bip39` e `chacha20poly1305` removidos. Cache de dev reduzido (`debug = "line-tables-only"`). Código formatado com `rustfmt` e sem avisos do `clippy`. |
| 2026-12-01 | Q1 registrada (modelo de conta: chave derivada × conta por servidor), decisão adiada. Início do M3. |
| 2026-12-01 | ✅ M3: o app conecta de verdade (`npc_client::net` com Tokio, reconexão 1→30 s), estado por servidor (`data.rs`), lista salva em `servers-<usuário>.json`, aviso de conexão, carregar mensagens antigas, "(editada)", sair do servidor. Dados fictícios só no modo `NPC_DEMO`. `NPC_DATA_DIR` para rodar dois NPCs. `scripts/host-teste.sh`. 20 testes. |
| 2026-12-01 | Correção: campo de texto com convite longo vazava para fora da caixa (agora recorta e rola com o cursor). |
| 2026-12-01 | ✅ M4: "Criar servidor" roda o host **dentro do app** (`hosts/<id>/`, porta 7777 ou a próxima livre; o dono entra sem convite; o servidor fica online enquanto o NPC estiver aberto e religa ao abrir). "Convidar pessoas" gera o convite pelo protocolo (`CreateInvite` → `InviteCreated`, qualquer membro pode convidar) com o endereço detectado (Tailscale → IPv6 → rede local) e explica para quem ele funciona. Editar/apagar ao passar o mouse na mensagem (dono apaga qualquer uma), com confirmação. "Apagar servidor" para o dono. Cache local em arquivo (decisão: sem SQLite no cliente). 23 testes. |
| 2026-12-01 | 🏷️ Nome definido: **NPC — Node Private Chat** (cada PC é um nó; o servidor é privado da turma). Nomes pessoais retirados do projeto (autor, textos, modo demonstração e testes). |
| 2026-12-01 | Correção: com o host desligado, o aviso não volta mais para "Conectando..." a cada tentativa (fica "Sem conexão, tentando de novo"). |
| 2026-12-01 | ✅ M5: **expulsar** (volta só com convite novo), **banir** com motivo (não volta nem com convite), **desbanir** na lista "Banidos", **sair do servidor** avisa o host. Só o dono modera; o dono não pode ser expulso nem sair (apaga o servidor). Quem sai continua autor das mensagens antigas ("Ex-membro"); se voltar, reaproveita o mesmo usuário. Migração `0002` (`users.left_at`). **UPnP** (`igd-next`, síncrono): o host pede ao roteador para abrir a porta UDP (1 h, renova a cada 20 min, fecha ao desligar) e detecta CGNAT. O convite deixa escolher o endereço: Internet (UPnP) · Tailscale · IPv6 · Rede local. `npc-host run` também abre a porta (`--no-upnp` para não abrir). Teste do cliente que às vezes falhava (tempo-limite igual ao do app) corrigido. 25 testes. |
| 2026-12-02 | Correção: diálogos com texto de várias linhas (ex.: convite) deixavam o botão para fora da caixa. |
| 2026-12-02 | 🔄 Moderação num **menu ⋯ (gerenciar)** por membro, no lugar de dois botões soltos: **Silenciar** 1h/6h/12h (e "Tirar o silêncio"), **Expulsar**, **Banir**. **Silenciar** é diferente do mudo da call: a pessoa continua escrevendo e vê as próprias mensagens, mas elas saem **ocultas** (`messages.hidden`) e só os admins veem (marcadas "silenciado · só admins veem"); os outros nem ficam sabendo do silêncio. Por enquanto "admin" = dono (cargos ainda não existem). Migração `0003`. 26 testes. |
| 2026-12-02 | Correção: servidor do app trocava de porta sem avisar quando a de sempre estava ocupada (ex.: NPC anterior ainda fechando), quebrando os convites dos amigos. Agora insiste na porta salva por ~4 s e, se mudar mesmo assim, avisa o dono. |
| 2026-12-02 | ✅ M6 (etapa 1): **voz de verdade**. Microfone e alto-falante pelo `cpal` (ALSA/PipeWire no Linux), Opus a 32 kbps com correção de perda (`opus`, libopus compilada junto: vai facilitar o Windows), detecção de fala (em silêncio nada é enviado), buffer de jitter por pessoa (reordena, inventa pacote perdido, corta atraso acumulado), mixer e reamostragem. O áudio vai em **datagramas QUIC** na mesma conexão do chat; o host só repassa os bytes para quem está no mesmo canal (não decodifica, não repassa de quem está mutado nem para quem ensurdeceu). Lista de quem está em cada canal para todo mundo (contador na barra lateral, ícone na lista de membros); reconexão no meio da call entra de novo sozinha. **Ainda não é P2P**: começamos pelo caminho que sempre funciona (pelo host); o P2P direto com criptografia ponta a ponta fica para o M6.5. Sem cancelamento de eco: usar fone. Exemplo `audio_devices` lista os dispositivos sem gravar. 36 testes. |
| 2026-12-02 | M7 (início): no Windows, `[::]` só aceita IPv6, então o app não conectaria por IPv4 (Tailscale, rede local). Agora as portas UDP são abertas com `socket2` em modo duplo (IPv4 + IPv6) explicitamente, com teste. Passo a passo para compilar no Windows no README (Git, Build Tools C++, Rust, CMake). 37 testes. |
| 2026-12-03 | O app agora libera a porta no **firewall do próprio PC** no Linux (firewalld via `firewall-cmd`/polkit, ou ufw via `pkexec`), além do roteador (UPnP). Pede a senha pela janela do sistema uma vez; a regra fica salva. Só mexe nas zonas da rede de verdade (Wi-Fi/cabo), não em Docker/VMs/Tailscale. O convite mostra se o firewall ficou bloqueando. Motivo: no Manjaro o firewalld bloqueava a entrada e o Windows não conectava. 39 testes. |
| 2026-12-04 | Call: **volume por pessoa** (0–200%, só para você, salvo por conta em `voz-<usuário>.json`) e **silenciar para mim** no menu ⋮ de cada pessoa; para o dono, **mutar na call** (a pessoa não consegue se desmutar, o host para de repassar o áudio, vale mesmo saindo e voltando) e **desconectar da call**. **Minimizar a call**: vira uma janelinha no canto com quem está na call (bolinha verde = falando) e os botões; aparece também em outras páginas. Painel direito mais largo (cresce com a janela) e grade de **3 pessoas por linha**. A lista da call agora é atualizada linha a linha (o menu aberto não fecha). Protocolo v2: os dois lados precisam da versão nova. 43 testes. |
| 2026-12-05 | Painel direito: só a call fica larga; membros e opções voltaram para 340px. Seção **Opções** agora abre e fecha (fechada por padrão), para não clicar em "Apagar servidor" sem querer com a call minimizada por perto. |
| 2026-12-05 | **Configurações do servidor** (Opções → Configurações do servidor), com **protocolo v3** (os dois PCs precisam da versão nova). **Geral**: nome, descrição, **ícone** (PNG/JPEG/WebP/GIF reduzido para 128×128, aparece na lista de servidores), **trancar o servidor** (ninguém novo entra, nem com convite), **todos podem convidar** (liga/desliga) e **guardar mensagens** (para sempre · 1 ano · 6 meses · 30 dias; o host apaga as mais velhas a cada hora). **Canais**: criar, renomear, subir/descer e apagar (sempre fica pelo menos 1 de texto). **Cargos** (só o dono): nome, cor e 8 permissões (convidar, apagar mensagens, silenciar, expulsar, banir, mutar na call, gerenciar canais, gerenciar servidor); o dono dá cargos pelo menu ⋯ do membro, e o cargo aparece com a cor embaixo do nome. Quem tem cargo de moderação só é moderado pelo dono. **Convites ativos** com cancelar. **Hospedagem** (servidor deste PC): **pausar/ligar** sem fechar o app e **exportar backup** (`.npcbackup` com banco, certificado e chave do servidor: guardar em lugar seguro). **Restaurar** em Criar servidor → "Restaurar de um backup..." (só a conta dona; os convites antigos continuam valendo). Migração `0004`. Seletor de arquivos nativo (`rfd`) e `image`. 47 testes. |
| 2026-12-05 | Barra lateral mostra a **foto do servidor** com o nome ao lado. Painel direito simplificado: fora ficam só **Convidar pessoas** (some para quem não pode convidar) e **Configurações do servidor** (todo mundo abre). Nas configurações, aba **Você** para todos (**silenciar servidor** de verdade, salvo na lista: tira a bolinha de não lido; **sair do servidor** com confirmação), aba **Banidos** para quem pode banir, e **Apagar servidor** em Hospedagem. "Todos os membros podem convidar" foi para a aba Convites e salva na hora. |
| 2026-12-05 | Barra lateral: o "Sair" (fechava o app) deu lugar a **mic**, **fone** e **teste de microfone**. Mutar/ensurdecer fora da call vale para a próxima call e fica salvo (`voz-<usuário>.json`). **Filtro de ruído de verdade** no microfone (`nnnoiseless`, RNNoise em Rust: tira ventilador, teclado e chiado), ligado por padrão; liga/desliga no teste de microfone ou no perfil. O teste mostra o nível do microfone (verde quando você seria transmitido) e o nome do microfone e da saída. "Sair da conta" continua no perfil. |
| 2026-12-05 | **Compartilhar tela** (simples), **protocolo v4**. Na call, o botão de tela abre a escolha do sistema (no Wayland, a janela do KDE/GNOME via portal + PipeWire; no Windows e X11, a tela principal). Vídeo **H.264** (`openh264`, modo "conteúdo de tela"), até **1280×720 a 15 quadros/s**, ~1,5 Mbps, com quadro completo a cada 4 s; captura pela `xcap`. Conversão de cor própria (reduz e converte numa passada: ~4 ms por quadro contra ~30 ms da biblioteca). Cada quadro vai numa **stream QUIC** própria; o host não decodifica, só repassa **para quem clicou em Assistir** (no mesmo canal de voz), e pula quadros de quem está lento até o próximo completo. Selo **AO VIVO** no quadrado da pessoa; assistir mostra a tela no lugar do chat e a call vai para o cantinho. Até **4 telas por canal**. Custo medido: enviar ~4 ms/quadro (≈6% de um núcleo), assistir ~2 ms/quadro (≈3%); o host gasta ~1,5 Mbps de envio por espectador de cada tela. No Linux o app passa a depender de `libpipewire-0.3` (presente nas distribuições atuais). |
| 2026-12-06 | Correções do teste do v0.2.0: **Linux** volta a compilar (Actions no Ubuntu 24.04 + `libwayland-dev`/`libegl-dev`; o PipeWire 0.3.48 do 22.04 não serve para a captura). **Compartilhar de novo** funciona no Windows (uma thread guarda a captura da tela e só liga/desliga). **Escolher o que compartilhar** no Windows/X11: telas e janelas com miniatura (janelas são capturadas mesmo cobertas). **Assistindo + canal de texto**: o chat aparece e a tela vai para uma janelinha (ampliar/parar). Botão **Assistir** não pisca mais. **Volume**: ajuste automático no microfone (sobe quem fala baixo até 8×, desce quem grita) e limitador suave na mistura. 53 testes. |
| 2026-12-06 | Correções do teste do v0.2.1, **protocolo v5**. Windows: captura pelo **Windows Graphics Capture** (jogos em tela cheia e janelas de jogos; cada compartilhamento abre e fecha a sua sessão). Tela parada reenvia o último quadro (quem começa a assistir vê na hora). **Quem está assistindo** aparece no quadrado da call (👁 e quantos), na tela aberta e na minha prévia. **Prévia da minha tela** no meu quadrado da call ou numa janelinha (esconder/parar). **Avisos de erro** em vermelho no alto + `npc-erros.log`. Erro de conexão mostra o endereço tentado. Dois servidores no mesmo PC: o segundo não pega mais a mesma porta só em IPv4. |
| 2026-12-12 | Correções do teste do v0.2.2 e da revisão do código (primeira vez compilando e testando **no Windows de verdade**). **P14/P15**: captura do Windows trocada por **DXGI Desktop Duplication própria**: sem a borda amarela em nenhum Windows; a imagem é reduzida para 720p e convertida para NV12 **na placa de vídeo** (Video Processor do D3D11) e só ela vem para a memória, por um rodízio de 3 texturas (a CPU nunca espera a placa); recria a duplicação quando o jogo entra/sai de tela cheia (`ACCESS_LOST`); janela = recorte da área dela na tela (mostra o que estiver na frente); a WGC fica de plano B se o DXGI não abrir. O cursor do mouse não aparece. **P16**: a escolha de tela descartava todas as janelas quando o Windows dava erro ao consultar tamanho/minimizada; agora mostra mesmo assim e anota no `npc-erros.log` quantas janelas viu e por que descartou cada uma. **P17**: só erro que derruba o microfone/alto-falante vira aviso na tela; engasgos e troca de aparelho vão só para o log. **Permissões**: quem é expulso/banido volta sem os cargos de antes; silenciado que edita uma mensagem antiga não burla mais o silêncio (a edição fica oculta e a mensagem some para os outros); apagar mensagem oculta não avisa quem nunca a viu; comandos de quem acabou de ser removido são ignorados. **Banco**: migrações com quebra de linha diferente (CRLF do build do Windows × LF) não impedem mais o servidor de ligar; `.gitattributes` fixa LF nos `.sql`. 62 testes. |
| 2026-12-12 | **Limite de 10 servidores hospedados por PC** (`MAX_HOSTED`, ao criar e ao restaurar backup; entrar em servidores dos outros continua sem limite). Medido: parado, 1 servidor = 13 MB no processo, 10 = 18 MB (~0,5 MB cada); a partir de ~20 acabavam as portas 7777–7796 com erro técnico, agora a mensagem explica. Limpeza: removidos `Changed::merge` e `Hub::online_count` (sem uso) e a dependência `dirs` do app; comentários "só o dono" atualizados para as permissões de cargo; checklist de funcionalidades marcado com o que já existe. Exemplo `many_hosts` para medir. |
| 2026-12-12 | **Protocolo v6.** Arquivo do perfil com extensão **`.npc`**. Modo claro trocado por uma paleta mais suave (inspirada no Catppuccin Latte). **Aperte para falar** (Windows): atalho padrão **Shift+V**, trocável no Perfil (tecla, combinação com Shift/Ctrl/Alt ou botões laterais do mouse); lido pelo sistema, funciona com o jogo em foco. **Foto de perfil**: PNG de até 48 KB (o app recorta o centro e reduz para 96×96), guardada no host (migração `0005_avatar`); a lista de membros leva só um identificador (8 bytes do SHA-256) e o app baixa cada foto uma vez (`FetchAvatars`), guardando em `avatars/`. A foto deste PC manda: ao conectar, se o host tiver outra, o app manda a daqui. A foto vai junto no arquivo do perfil. **Menções**: `@Nome` vira `<@id>` no texto (nome pode repetir/mudar), sugestões ao digitar `@`, mensagem que me menciona fica destacada e o canal/servidor ganham um "@" vermelho (mesmo silenciado). **Notificações**: só de menções (as outras mensagens só marcam como não lidas); com o app em outra janela, notificação do Windows (registro do nome/ícone em `HKCU\...\AppUserModelId\NPC.App`, sem administrador) ou `notify-send` no Linux; com o app na frente em outro canal, aviso dentro do app; "Não perturbe" não avisa. **Imagens no chat** (pensado para host em PC fraco): quem envia reduz para no máximo 1280 px e grava JPEG de até 220 KB; o host só confere o começo do arquivo e o tamanho e guarda (sem abrir a imagem), no máximo 300 MB, apagando as mais antigas (a mensagem fica, com "imagem apagada"); 3 imagens de uma vez e depois uma a cada 5 s por pessoa; apagar a mensagem apaga a imagem. O app baixa só as imagens do canal aberto (até 20 por pedido), guarda com miniatura em `images/` (até 500 MB) e abre grande com "Salvar imagem". Migração `0006_images`. Mensagens privadas/amigos ficaram para depois. |
| 2026-12-11 | 🔄 **Conta = chave sorteada + arquivo de perfil** (decisão do dono; ninguém usa o app ainda, contas antigas não migram). **Criar conta pede usuário + senha**: o app sorteia a chave, calcula a chave do arquivo com a senha (Argon2id, sal sorteado) e já grava o arquivo `perfil-<usuário>.npc` na pasta do app; a chave do arquivo fica no `identity.key` (junto da semente, sem perda de segurança), então o arquivo é regerado atualizado sem pedir a senha. Perfil → Conta → **Exportar arquivo do perfil** abre o "Salvar como" em **Downloads** (leva nome, cor, bio e servidores dos outros; os hospedados ficam de fora). "Abrir perfil" lê o `.npc` com a senha. Aviso para exportar ao abrir o app, no Perfil e ao sair da conta, até ser feito (`backup=1`). Criptografia ChaCha20-Poly1305 do `ring` (já vinha com o rustls); limites nos parâmetros do Argon2 lidos do arquivo. **Visual mais escuro** (superfícies quase pretas, destaques do Tokyo Night) e tema escuro como padrão. |
