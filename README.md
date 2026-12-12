# NPC — Node Private Chat

Chat privado estilo Discord, **nativo e leve** (feito para rodar junto com jogos num PC modesto)
e **sem servidor central**: cada servidor roda no computador de quem o criou.

![Servidor](docs/screenshots/servidor.png)

> 📄 Decisões, banco de dados, roteiro e registro de alterações: **[docs/NPC.md](docs/NPC.md)**

## Estado atual

| Marco | Status |
|---|---|
| M0 · Interface (dados de exemplo) | ✅ |
| M1 · Identidade (chave Ed25519 sorteada + arquivo de perfil com senha) | ✅ |
| M2 · Host (QUIC + SQLite) | ✅ |
| M3 · Cliente conversando com o host | ✅ |
| M4 · Criar servidor e convidar pelo app, editar/apagar, cache | ✅ |
| M5 · Expulsar, banir, abrir a porta no roteador (UPnP) | ✅ |
| M6 · Voz em canal (Opus, passando pelo host) | ✅ |
| M6.5 · Voz P2P direta, push-to-talk, volume por pessoa | ⏳ |

## Estrutura

```
NPC/
├── Cargo.toml              workspace + versões centralizadas das dependências
├── crates/
│   ├── npc-common/         código compartilhado
│   │   └── src/
│   │       ├── identity.rs     chave sorteada e arquivo de perfil (Argon2id + ChaCha20-Poly1305)
│   │       ├── protocol.rs     mensagens cliente ↔ host
│   │       ├── net.rs          QUIC/TLS, convite npc://, frames
│   │       └── client.rs       conexão + login por assinatura
│   ├── npc-host/           servidor (roda no PC do dono)
│   │   ├── migrations/         esquema SQLite
│   │   ├── src/
│   │   │   ├── main.rs         linha de comando (init, run, invite, info)
│   │   │   ├── lib.rs          arquivos do host, iniciar/parar
│   │   │   ├── server.rs       conexões, autenticação, comandos
│   │   │   └── db.rs           consultas SQL
│   │   └── tests/e2e.rs        testes de ponta a ponta (QUIC real)
│   └── npc-client/         aplicativo desktop
│       ├── ui/                 interface Slint (.slint) + ícones
│       ├── src/
│       │   ├── lib.rs          parte sem interface (testável):
│       │   ├── net.rs            conexões com os hosts (Tokio), reconexão automática
│       │   ├── data.rs           estado de cada servidor, não lidas, lista salva
│       │   ├── main.rs         janela e eventos
│       │   ├── ui_models.rs    estado → modelos da interface
│       │   ├── demo.rs         servidores fictícios (NPC_DEMO / screenshots)
│       │   ├── profile.rs      perfil local
│       │   ├── snapshot.rs     renderização fora da tela (dev)
│       │   └── util.rs         cores, horários, iniciais
│       └── tests/net_e2e.rs    app ↔ host real (conversa, queda e reconexão)
├── docs/
│   ├── NPC.md              documento do projeto
│   ├── design/             layouts originais
│   └── screenshots/        telas geradas por scripts/snapshots.sh
└── scripts/
    ├── snapshots.sh        gera as screenshots sem abrir janela
    └── host-teste.sh       sobe um servidor de teste e mostra o convite
```

## Requisitos

- Rust **1.92+** (`rustup` ou `pacman -S rust`)
- Linux: `fontconfig`, `libxkbcommon`, `wayland` (já vêm no Manjaro/KDE)
- Opcional: ImageMagick (para `scripts/snapshots.sh`)

### Windows

**Só para usar:** baixe o `.exe` pronto. No GitHub, abra **Actions → Build**, clique na execução mais recente (✅) e baixe **NPC-windows** em *Artifacts*. Descompacte e abra o `NPC.exe`. Os executáveis só são gerados quando uma versão nova é criada (tag `v*`) ou pelo botão **Run workflow** em Actions → Build. As versões ficam em **Releases**.

No **Linux**, baixe **NPC-linux-AppImage** no mesmo lugar, descompacte e dê permissão de executar
(botão direito → Propriedades → Permissões → "É executável", ou `chmod +x NPC-x86_64.AppImage`). Depois é só abrir com dois cliques.
Se a sua distribuição reclamar de FUSE, use o **NPC-linux-tar** (`tar xzf NPC-linux-x86_64.tar.gz && ./NPC/npc`).

Para gerar o AppImage localmente: `cargo build --release -p npc-client && scripts/appimage.sh` (precisa do `appimagetool`).

**Para compilar no Windows**, instale, nesta ordem (o padrão de cada instalador serve):

1. **Git**: <https://git-scm.com/download/win>
2. **Visual Studio Build Tools**: <https://visualstudio.microsoft.com/visual-cpp-build-tools/>, marcando **"Desenvolvimento para desktop com C++"**
3. **Rust**: <https://rustup.rs> (`rustup-init.exe`, opção padrão)
4. **CMake**: <https://cmake.org/download/> (marque "Add CMake to the PATH"); compila o Opus da voz

Depois, num terminal novo (PowerShell):

```powershell
git clone https://github.com/NandsonCunha/NPC.git
cd NPC
git checkout dev
cargo run -p npc-client --release
```

A primeira compilação demora (10–20 min). Os dados ficam em `%APPDATA%\npc`.
Na primeira vez que o app abrir um servidor, o **Firewall do Windows** pergunta: permita em **redes privadas**.

## Rodar

```bash
# Aplicativo
cargo run -p npc-client
cargo run -p npc-client --release      # versão otimizada (mais leve)

# Servidor
cargo run -p npc-host -- init --name "Os Brabos"
cargo run -p npc-host -- run
cargo run -p npc-host -- invite --uses 5 --hours 24
```

## Testar uma conversa de verdade (no mesmo PC)

```bash
# 1. Abra o app, entre com a sua conta e clique em "Criar servidor"
cargo run -p npc-client

# 2. No servidor: "Convidar pessoas" → "Copiar"

# 3. Um segundo NPC, com outra conta (pasta de dados separada):
NPC_DATA_DIR=/tmp/npc-amigo cargo run -p npc-client
#    → entre com outro usuário, "Entrar com convite" e cole
```

No convite você escolhe o endereço: **Internet** (o app pediu ao roteador para abrir a porta via UPnP), **Tailscale**, **IPv6** ou **Rede local**. Se o roteador não abrir a porta, ou a operadora usar CGNAT, o app avisa: aí o caminho é o Tailscale.

Sem interface: `./scripts/host-teste.sh` sobe um servidor pelo terminal (`npc-host`), útil para deixar ligado 24/7.

## Desenvolvimento

```bash
cargo test --workspace                 # todos os testes
./scripts/snapshots.sh                 # atualiza docs/screenshots/
NPC_DEMO=server,voice,light cargo run -p npc-client   # abre direto num estado
```

| Variável | Para que serve |
|---|---|
| `NPC_DEMO` | Modo demonstração (servidores fictícios, sem rede). Estados: `login`, `server`, `voice`, `profile`, `join`, `create`, `invite`, `edit`, `offline`, `light`, `dark` |
| `NPC_DATA_DIR=pasta` | Usa outra pasta de dados (rodar dois NPCs com contas diferentes no mesmo PC) |
| `NPC_SNAPSHOT=arquivo.ppm` | Renderiza fora da tela e sai (usa identidade descartável) |
| `RUST_LOG=npc_host=debug` | Mais detalhes no log do host |

### Onde ficam os dados

| Arquivo | O que é |
|---|---|
| `~/.local/share/npc/identity.key` | Sua chave neste PC (permissão 600). Apagar = "sair da conta"; para voltar, abra o arquivo de perfil (`.npc`) que você salvou. |
| `~/.local/share/npc/profile.conf` | Nome, bio, status e cor |
| `~/.local/share/npc/servers-<usuário>.json` | Servidores em que você entrou (o app reconecta sozinho) |
| `~/.local/share/npc/hosts/<id>/` | Servidores que você criou pelo app (banco, certificado e chave do host) |
| `~/.local/share/npc/cache/<usuário>/` | Últimas mensagens de cada servidor, para ver mesmo com o host desligado |
| `~/.local/share/npc/host/` | Dados do servidor que você hospeda (permissão 700) |

### Convenções

- Código e comentários em português; identificadores em inglês.
- Formatação: `rustfmt.toml` (largura 120) e `.editorconfig`.
- Toda mudança de decisão vai para o **Registro de alterações** em `docs/NPC.md`.
