<div align="center">

# colab-manager

**Suas GPUs do Google Colab sob demanda — e nunca mais queimando créditos à toa.**

Transforme o Colab numa nuvem de GPU própria: pods com um clique para ComfyUI,
vLLM ou llama.cpp, acessíveis como um serviço local e desligados sozinhos
quando ficam ociosos.

[![docker](https://github.com/jonasrodrigues93/colab-manager/actions/workflows/docker.yml/badge.svg)](https://github.com/jonasrodrigues93/colab-manager/actions/workflows/docker.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/built%20with-Rust-orange)
![Docker](https://img.shields.io/badge/docker-amd64%20%7C%20arm64-2496ED)

[English](README.md) | **Português (Brasil)**

![Dashboard](docs/screenshots/dashboard.png)

</div>

## Por que o colab-manager

O Colab te dá um orçamento mensal de unidades de computação e GPUs potentes —
mas foi feito para notebooks, não para serviços. As VMs não pausam, nada as
desliga quando você sai, e todo reinício começa com o disco vazio.
**O colab-manager resolve os três.**

| | Colab puro | Com colab-manager |
|---|---|---|
| **Subir um serviço com GPU** | Abrir notebook, reinstalar tudo, copiar URLs à mão | `cm pod start comfy` ou um clique — instalação, restauração e health check automáticos |
| **Usar** | Só pelo notebook, ou túneis improvisados | Um endereço fixo como `http://localhost:18188`, pronto para navegador, apps e agentes |
| **Esquecer ligado** | Queima créditos a noite toda | Desligamento por ociosidade, limites diário e mensal, e um watchdog dentro da VM se sua máquina sumir |
| **Seus arquivos** | Somem junto com a VM | Pastas do usuário salvas ao parar e restauradas no próximo início |
| **Automação** | Manual | CLI em JSON, API HTTP e uma skill pronta para agentes |

## O que você ganha

- 🚀 **Pods com um clique.** Templates reutilizáveis (hardware + `install.sh` +
  `start.sh`) viram pods com nome que você liga, desliga e recria quando quiser
  — escolha a GPU (T4, L4, A100, H100, TPU…) a cada início.
- 🔌 **Serviços com cara de local.** Cada pod ganha uma porta fixa via SSH, então
  ComfyUI ou um endpoint compatível com OpenAI funcionam como se
  rodassem na sua máquina.
- 💸 **Gasto sob controle.** Saldo e consumo ao vivo, histórico e previsão por
  template, reserva mínima de saldo, limites diário e mensal — checados antes de
  cada início e durante a execução.
- 🛟 **Uma rede de segurança que não dorme.** Um dead-man switch roda *dentro* da
  VM: se os heartbeats param por 5 minutos (notebook dormiu, rede caiu), ele
  salva seus arquivos e libera a GPU sozinho.
- 🤖 **Feito para agentes.** `cm` fala JSON com códigos de saída estáveis, leases
  mantêm a VM viva enquanto um agente trabalha, e `cm attach` se encaixa direto
  no [llama-swap](https://github.com/mostlygeek/llama-swap) para LLMs que escalam
  a zero.
- 🏠 **Roda onde você quiser.** Na sua estação de trabalho, ou em Docker num
  servidor doméstico / NAS, com dashboard e pods disponíveis para toda a rede.
- 🔐 **Privado por padrão.** Tudo fica na sua máquina: estado em SQLite,
  credenciais num arquivo `0600`, segredos no keyring do sistema (ou no banco
  local, no Docker), mascarados em todos os logs.

## Feito para

- 🎨 **Estúdios de imagem.** Um pod de ComfyUI numa A100 quando a ideia vem,
  custo zero quando não. Seus workflows e resultados voltam a cada início.
- 🧠 **Endpoints de LLM privados.** vLLM ou llama.cpp atrás de uma URL
  compatível com OpenAI para seus apps, IDE e agentes.
- 📉 **Modelos que escalam a zero.** Com o [llama-swap](https://github.com/mostlygeek/llama-swap),
  a primeira requisição liga a GPU e a VM some quando o modelo é descarregado.
- 🧪 **Sandboxes de GPU para agentes.** Agentes ligam, usam e desligam suas
  próprias GPUs pela CLI — dentro dos limites de gasto que você definir.

## Como funciona

1. **Escolha um template.** Exemplos prontos vêm em
   [examples/templates](examples/templates); criar o seu é um arquivo YAML e
   dois scripts shell.
2. **Ligue um pod.** O colab-manager aloca a VM do Colab, instala, restaura seus
   arquivos, verifica o serviço e abre o túnel — com o progresso ao vivo no
   dashboard.
3. **Use e pode sair.** O serviço responde numa porta fixa. Ociosidade, limites
   de gasto e o watchdog dentro da VM desligam tudo por você.

## Comece em um minuto

```bash
docker run -d --name colab-manager --restart unless-stopped \
  -p 3840:3840 -p 18000-18019:18000-18019 \
  -v colab-manager-data:/data \
  ghcr.io/jonasrodrigues93/colab-manager:latest
```

Abra `http://<seu-servidor>:3840`, entre com o Google e faça deploy de um
template. Instalação nativa, tour da CLI e configuração em NAS:
**[o guia](docs/GUIDE.md)** (em inglês).

## Documentação

| | |
|---|---|
| 📘 [Guia](docs/GUIDE.md) | Instalação (Docker ou código), primeiros passos, CLI, servidores sem desktop, segurança |
| 🧩 [Templates](docs/TEMPLATES.md) | Crie seus próprios pods |
| 🤖 [Skill para agentes](docs/SKILL.md) | Como agentes de código operam o colab-manager (`cm skill`) |
| 🔗 [API HTTP](docs/API.md) | `/api/v1` para integrações |
| 🏗️ [Arquitetura](docs/PROJECT.md) | Como funciona por dentro |

---

O colab-manager é um projeto open source independente, sem vínculo ou endosso
do Google. Ele roda na sua própria conta do Colab pelo `google-colab-cli`
oficial, dentro das unidades de computação do seu plano.

Distribuído sob a [licença MIT](LICENSE).
