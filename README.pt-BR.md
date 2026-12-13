# colab-manager

[English](README.md) | **Português (Brasil)**

Use suas VMs do Google Colab como uma frota serverless: templates reutilizáveis,
pods sob demanda, bridges de serviço locais e guard-rails de gasto — para que
suas unidades de computação mensais nunca sejam queimadas em GPUs ociosas.

`colab-manager` é um **daemon** (na sua máquina, ou em Docker num servidor / NAS) mais uma **CLI pensada para agentes** (`cm`)
e uma **Web UI**. Ele conduz o CLI oficial do
[Google Colab](https://github.com/google-colab) (`google-colab-cli`) para criar,
configurar, expor e destruir VMs do Colab, mantendo-as seguras mesmo que você
saia da frente.

![Dashboard](docs/screenshots/dashboard.png)

## Por que isso existe

O Google Colab te dá uma mensalidade de **unidades de computação (CU)** e um
conjunto de VMs efêmeras:

- **VMs não podem ser pausadas nem ter snapshot.** Parar destrói o disco;
  iniciar reconstrói o ambiente do zero.
- **O Colab pessoal não tem desligamento por ociosidade.** Uma VM com GPU
  ociosa continua queimando CU até alguém rodar `colab stop` — e à noite, ou
  enquanto um agente trabalha em outro lugar, esse alguém nunca chega.
- **Você e seus agentes querem GPU sob demanda.** Uma box de ComfyUI para gerar
  imagens, um servidor `llama.cpp` compatível com OpenAI, uma bancada descartável
  — ligada quando precisa, desligada quando ociosa, sem babysitting manual.

O `colab-manager` transforma essa restrição em uma frota confiável:

| Ideia | O que significa aqui |
|---|---|
| **Template** | Uma receita reutilizável: hardware, `install.sh`, `start.sh`, contrato de serviço, limites. |
| **Pod** | Um deploy persistente de um template: nome próprio, preferência de GPU, porta local e arquivos salvos. |
| **Bridge local** | Todo serviço em execução fica acessível em `http://127.0.0.1:<porta>` através de um túnel SSH até a VM. |
| **Interruptor de homem-morto** | Um watchdog *dentro da VM* a libera se o seu computador parar de enviar batimentos. |
| **Guard-rails de gasto** | Tetos por sessão, diário e mensal; reserva mínima de saldo antes de iniciar. |
| **Agent-first** | `cm` fala JSON com códigos de saída estáveis; há API HTTP e uma skill de operação embutida (`cm skill`). |

## Telas

| | |
|---|---|
| ![Dashboard](docs/screenshots/dashboard.png) | ![Templates](docs/screenshots/templates.png) |
| **Dashboard** — pods rodando e desligados, progresso do setup, créditos, atividade | **Templates** — receitas, GPUs e custo, deploy |
| ![History](docs/screenshots/history.png) | ![Settings](docs/screenshots/settings.png) |
| **History** — gasto por dia e por template, previsão | **Settings** — limites de gasto, timeout de alocação, hardware, conta |
| ![Secrets](docs/screenshots/secrets.png) | |
| **Secrets** — valores guardados no keyring e injetados nos pods que os usam | |

## Como funciona (versão curta)

```
você · agente · browser · llama-swap
        │   http://127.0.0.1:<porta local>
        ▼
colab-managerd (daemon local, 127.0.0.1:3840)
        │   túnel SSH -L  (ProxyCommand: colab ssh --proxy-mode)
        ▼
VM do Colab :<porta da VM>   ◄── batimento (heartbeat) a cada 60 s
        │                        (o watchdog na VM libera a VM
        ▼                         se os batimentos pararem por 5 min)
API do Google Colab (via google-colab-cli)
```

Iniciar um pod roda quatro fases registradas — **alocação → install → restore →
health check** — e então o serviço fica vivo numa porta local fixa. Parar faz o
backup das pastas de usuário do template e destrói a VM. Tudo (sessões, gastos,
histórico, leases) fica salvo localmente em SQLite; segredos vivem no keyring do
seu sistema.

Detalhes completos: [docs/PROJECT.md](docs/PROJECT.md) (arquitetura),
[docs/TEMPLATES.md](docs/TEMPLATES.md) (criação de templates),
[docs/API.md](docs/API.md) (API HTTP), [docs/SKILL.md](docs/SKILL.md) (guia para agentes).

## Instalação

Duas formas de rodar: **Docker** num servidor ou NAS (sem desktop), ou
**a partir do código** na sua estação de trabalho.

### Docker (servidor / NAS)

A imagem `ghcr.io/jonasrodrigues93/colab-manager` (linux/amd64 e linux/arm64)
traz o daemon, o `cm`, o `ssh` e o `google-colab-cli`. Parta do exemplo
[deploy/docker-compose.yml](deploy/docker-compose.yml):

```bash
curl -O https://raw.githubusercontent.com/jonasrodrigues93/colab-manager/master/deploy/docker-compose.yml
docker compose up -d
```

ou com `docker run`:

```bash
docker run -d --name colab-manager --restart unless-stopped \
  -p 3840:3840 -p 18000-18019:18000-18019 \
  -v colab-manager-data:/data \
  ghcr.io/jonasrodrigues93/colab-manager:latest
```

Depois abra `http://<servidor>:3840` e clique em **Sign in with Google**. O
Google só redireciona de volta para `localhost`, então, quando o dashboard é
acessado pela rede, a página mostra um link e um campo para colar o código que
o Google exibe. `docker exec -it colab-manager cm login` faz o mesmo pelo
terminal.

| Configuração | Padrão na imagem | Significado |
|---|---|---|
| Porta `3840` | publicada | Dashboard e `/api/v1`. |
| `CM_PORT_RANGE` | `18000-18019` | Cada pod recebe sua porta local dessa faixa. Publique a mesma faixa (`-p 18000-18019:18000-18019`); para mais pods, amplie as duas juntas. |
| Volume `/data` | — | Credencial do Google, templates, estado SQLite, backups, logs. Mantenha entre atualizações. |
| `CM_HOST` | `0.0.0.0` | Endereço de escuta dentro do container; as pontes dos pods seguem ele. |

Um pod rodando fica em `http://<servidor>:<porta do pod>`; os links do
dashboard usam o host pelo qual você o abriu. Qualquer comando da CLI roda com
`docker exec colab-manager cm <comando>`.

Tags: `latest` (branch padrão), `X.Y.Z` / `X.Y` (releases) e `sha-<commit>`.
Para construir a imagem você mesmo: `docker build -t colab-manager .`.

> Nem o dashboard nem as portas dos pods têm autenticação. Publique-os só numa
> rede confiável, ligue-os a uma interface (`-p 192.168.1.10:3840:3840`) ou
> coloque-os atrás de um proxy reverso / VPN. Segredos de templates exigem um
> keyring do sistema, que o container ainda não tem.

### A partir do código (estação de trabalho)

Requisitos:

- **Linux ou macOS** (usa `ssh`/`ssh-keygen`; no Linux também há limpeza quando o
  pai morre, para os túneis).
- **Rust** — a toolchain é fixada pelo `rust-toolchain.toml` (edition 2024).
- **`google-colab-cli`** (o CLI oficial do Colab) fornecendo o binário `colab` no
  `PATH` ou em `~/.local/bin/colab`. Pode ser sobrescrito com `COLAB_BIN`.
- Um **keyring do sistema** (Secret Service) se você quiser usar segredos de templates.

```bash
cargo build --release --workspace
# os binários ficam em target/release/: colab-managerd e cm
```

Opcionalmente coloque `target/release` no seu `PATH`, ou instale os binários:

```bash
cargo install --path crates/cm-cli    # instala o `cm`
cargo install --path crates/cm-web    # instala o `colab-managerd`
```

## Primeiros passos

```bash
cm daemon start                      # ou: cargo run --bin colab-managerd
cm login                             # login Google: abra a URL, cole o código

# Web UI: http://127.0.0.1:3840

cm template list
cm pod create my-comfy --template image-studio --gpu l4 --wait
# → pronto; o ComfyUI está em http://127.0.0.1:18188 (ou na porta do pod)

cm status --json                     # pods, saldo, taxas, leases, segredos faltando
cm pod stop my-comfy                 # faz backup das pastas de usuário e destrói a VM
cm usage --refresh                   # saldo, taxa ao vivo, previsão
```

A CLI inicia o daemon sozinha quando ele não está rodando, e todo comando aceita
`--json` para saída legível por máquina.

### Scale-to-zero com llama-swap

`cm attach` transforma um template num processo em primeiro plano supervisionado:
inicia a VM, espera o health check, renova um lease enquanto você usa, e pode
parar a VM ao sair se nenhum outro lease permanecer.

```yaml
# config.yaml do llama-swap
healthCheckTimeout: 600
models:
  "colab/qwen-72b":
    proxy: "http://127.0.0.1:18080"
    cmd: "cm attach chat-brain --gpu a100 --down-on-exit --ttl 120"
    checkEndpoint: "/health"
    ttl: 900
```

A primeira requisição por esse modelo sobe uma VM do Colab; quando o llama-swap descarrega
o modelo, a VM desliga. Você paga só pelo que usa.

## A CLI em resumo

| Comando | O que faz |
|---|---|
| `cm login` / `cm logout` | Login Google / limpa credenciais salvas |
| `cm daemon start\|stop\|status` | Gerencia o daemon local |
| `cm template create\|list\|show\|update\|delete\|script` | Cria e inspeciona templates |
| `cm pod create\|start\|stop\|list\|delete` | Deploy e gestão de pods persistentes |
| `cm up` / `cm down` / `cm extend` | Inicia/para/mantém viva uma sessão |
| `cm wait-ready` / `cm status` / `cm logs [-f]` | Espera ficar pronto, inspeciona, stream de logs |
| `cm ssh <pod> -- <cmd>` | Shell ou comando na VM em execução |
| `cm pull <pod> <remoto> [local]` | Baixa artefatos antes da VM morrer |
| `cm backup` / `cm attach` | Backup manual das pastas de usuário / uso supervisionado em primeiro plano |
| `cm lease list\|acquire\|release` | Leases que impedem a VM de desligar por ociosidade |
| `cm secret set\|list\|delete` | Segredos no keyring injetados nos scripts da VM |
| `cm limits show\|set` | Saldo mínimo, tetos diário/mensal, dia de cobrança |
| `cm usage [--refresh]` | Saldo, taxa, previsão |
| `cm skill` | Imprime o guia embutido para agentes |

Os códigos de saída são estáveis: `0` ok, `2` uso incorreto/não encontrado,
`3` bloqueado por limites de gasto, `4` timeout de espera, `5` daemon
inacessível ou falha do Colab.

## Onde as coisas ficam

| Caminho | Conteúdo |
|---|---|
| `~/.config/colab-manager/templates/<id>/` | `template.yaml`, `install.sh`, `start.sh` |
| `~/.config/colab-manager/colab-adc.json` | Credenciais Google gerenciadas (modo `0600`) |
| `~/.local/share/colab-manager/state.db` | SQLite: sessões, pods, gastos, histórico, leases, limites |
| `~/.local/share/colab-manager/userdata/<pod>/` | Backups das pastas de usuário (`latest.tar.gz`, `previous.tar.gz`) |
| `~/.local/share/colab-manager/logs/` | Log do daemon (rotacionado) |
| Keyring do sistema, serviço `colab-manager` | Valores dos segredos de templates |

Na imagem Docker tudo isso fica no volume `/data`.

Sobrescritas por ambiente: `CM_CONFIG_DIR`, `CM_DATA_DIR`, `CM_HOST`, `CM_PORT`,
`CM_PORT_RANGE` (faixa de portas dos pods, ex.: `18000-18019`), `CM_BRIDGE_HOST`
(endereço de escuta das pontes dos pods, padrão `CM_HOST`), `COLAB_BIN`,
`COLAB_CLI_SESSIONS_FILE`, `CM_DAEMON_URL`.

## Servidor sem desktop, sem Docker

Os binários também rodam direto numa máquina sem desktop (precisa de `ssh`,
`ssh-keygen` e `google-colab-cli` no `PATH`):

1. Inicie o daemon na rede local: `colab-managerd --host 0.0.0.0`
   (ou `CM_HOST=0.0.0.0`). As pontes dos pods usam o mesmo endereço; use
   `CM_BRIDGE_HOST` para ligá-las em outro e `CM_PORT_RANGE` para fixar as portas.
2. Faça login em `http://<servidor>:3840` (fluxo de copiar e colar o código)
   ou com `cm login` via SSH.
3. Mantenha rodando com systemd, ex.: `/etc/systemd/system/colab-manager.service`:

   ```ini
   [Unit]
   Description=colab-manager daemon
   After=network-online.target
   Wants=network-online.target

   [Service]
   User=seuusuario
   Environment=CM_HOST=0.0.0.0
   Environment=CM_PORT_RANGE=18000-18019
   Environment=PATH=/home/seuusuario/.local/bin:/usr/local/bin:/usr/bin:/bin
   ExecStart=/usr/local/bin/colab-managerd
   Restart=on-failure

   [Install]
   WantedBy=multi-user.target
   ```

   depois `sudo systemctl enable --now colab-manager`.

## Modelo de segurança

- A partir do código, o daemon escuta **somente em loopback** por padrão
  (`127.0.0.1:3840`); nada é exposto na sua rede. A imagem Docker escuta em
  todas as interfaces dentro do container, então fica acessível exatamente o
  que você publica com `-p` / `ports:`.
- As credenciais Google são um arquivo ADC de *authorized-user* com modo `0600`,
  escrito fora do repositório; `cm logout` o remove.
- Segredos de templates nunca tocam YAML, SQLite ou logs: vivem no keyring do
  sistema e são injetados nos scripts da VM como variáveis de ambiente
  (`/content/cm/secrets.env`, modo `0600`), e são redigidos (`***`) em toda linha
  de log e mensagem de erro.
- Ressalva que vale conhecer: uma VM do Colab é uma **máquina compartilhada
  hospedada pelo Google**. Tudo que roda lá pode ler os segredos injetados
  enquanto a sessão viver. Use segredos que você possa aceitar expor ao runtime.

## Desenvolvimento

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

A camada do Colab fica atrás de uma trait `ColabClient` com um mock em memória
determinístico, então o daemon e toda a API são testados por integração sem
tocar no Google. Os specs de design de cada feature ficam em
[docs/specs/](docs/specs/).

## Licença

MIT — veja [LICENSE](LICENSE).