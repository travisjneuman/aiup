# Catalog (2026.12.22-01)

Generated from `aiup catalog --markdown`.

239 of 300 tools have a Linux install target and 215 have a Windows one. The Linux and Windows columns name the channel aiup prefers there. A blank cell means the catalog has no install target for that system.

## ⚙️ Essentials (`infra`)

Runtimes and installers other tools need

| Id | Label | Linux | Windows |
|---|---|---|---|
| `brew` | Homebrew: required for formulae, casks, and Node/npm on this system (not removable) | vendor |  |
| `npm` | Node/npm via Homebrew (infrastructure; update-only, not removable) | pacman | winget |
| `uv` | Astral uv/uvx: Python toolchain (also installs the uv-tool items) | script | script |
| `fzf` | fzf: command-line fuzzy finder | pacman | winget |
| `deno` | Deno runtime | script | winget |
| `bun` | Bun JavaScript runtime, bundler, test runner, and package manager | script | script |
| `pnpm` | pnpm fast, disk-efficient JavaScript package manager (official npm package) | script | winget |
| `mise` | mise: polyglot runtime/tool version manager | script | winget |

## 🤖 Coding assistants (`coding-agents`)

Terminal coding agents from AI and developer tool companies

| Id | Label | Linux | Windows |
|---|---|---|---|
| `claude` | Claude Code: Anthropic native CLI | vendor | vendor |
| `copilot` | GitHub Copilot CLI: @github/copilot | npm | winget |
| `codex` | OpenAI Codex CLI: @openai/codex | npm | npm |
| `antigravity` | Google Antigravity CLI (agy) | script | script |
| `grok` | Grok Build: xAI official CLI | vendor | vendor |
| `gemini` | Google Gemini CLI: enterprise and API key accounts only; personal accounts moved to Antigravity CLI | npm | npm |
| `warp` | Warp Agent CLI (warp) | script | script |
| `cursor` | Cursor CLI (agent; legacy cursor-agent) | script | scoop |
| `qwen` | Qwen Code: @qwen-code/qwen-code | npm | npm |
| `amp` | Amp: frontier coding agent CLI | script | script |
| `kiro` | Kiro CLI: Amazon Q Developer CLI successor | script | script |
| `droid` | Factory Droid: Factory.ai coding agent | script | npm |
| `kimi` | Kimi Code CLI: Moonshot (kimi-code) | npm | winget |
| `vibe` | Mistral Vibe: open-source CLI coding assistant | script | uv |
| `devin-cli` | Devin CLI: Cognition coding agent | script | script |
| `auggie` | Auggie: Augment Code CLI (@augmentcode/auggie) | npm | npm |
| `junie` | Junie CLI: JetBrains coding agent (@jetbrains/junie) | script | script |
| `letta` | Letta Code: stateful agent CLI (@letta-ai/letta-code) | npm | npm |
| `qoder` | Qoder CLI: @qoder-ai/qodercli | script | script |
| `muse-code` | Muse Code: Meta terminal coding agent (muse) | script | script |
| `minimax-code` | MiniMax Code: open-source terminal coding agent (mcode) | npm | npm |
| `codebuddy-code` | CodeBuddy Code: Tencent terminal coding agent (codebuddy) | npm | npm |
| `command-code` | Command Code: terminal coding agent (commandcode) | npm | npm |

## 🤝 Community coding agents (`community-agents`)

Open-source and independent agents that write and edit code in the terminal

| Id | Label | Linux | Windows |
|---|---|---|---|
| `pi` | Pi coding agent: @earendil-works/pi-coding-agent | npm | npm |
| `kilo` | Kilo Code CLI: @kilocode/cli | npm | npm |
| `opencode` | OpenCode 2: official installer | vendor | npm |
| `aider` | Aider: git-native pair programming CLI | script | script |
| `goose` | Goose: open-source agent CLI | script | script |
| `crush` | Crush: Charm agentic TUI (@charmland/crush) | npm | winget |
| `cline` | Cline CLI: npm cline | npm | npm |
| `codewhale` | Codewhale: terminal coding agent (formerly DeepSeek TUI) | npm | npm |
| `dcode` | Deep Agents Code: LangChain terminal coding agent (dcode) | script | uv |
| `forgecode` | Forge Code: terminal coding agent (forge) | npm | npm |
| `vtcode` | VT Code: Rust terminal coding agent with ACP | cargo | winget |
| `jcode` | jcode: Rust coding agent for the terminal | script | scoop |
| `gptme` | gptme: open-source AI assistant in your terminal | pipx | pipx |
| `nanocoder` | Nanocoder: local-first terminal coding agent | npm | npm |
| `codebuff` | Codebuff: terminal coding agent, replaced by Freebuff | npm | npm |
| `freebuff` | Freebuff: terminal coding agent from the Codebuff team | npm | npm |

## 🧰 Agent helpers (`agent-tools`)

Add-ons for coding agents: usage reports, specs, memory, status lines, rules

| Id | Label | Linux | Windows |
|---|---|---|---|
| `ccusage` | ccusage: token and cost reports from local agent logs | npm | npm |
| `claude-code-router` | Claude Code Router: send Claude Code requests to other model providers (ccr) | npm | npm |
| `skills` | skills: Vercel CLI that adds agent skills to a project | npm | npm |
| `specify` | Spec Kit (specify): GitHub toolkit for spec-driven development | uv | uv |
| `openspec` | OpenSpec: spec-driven development for coding agents | npm | npm |
| `beads` | Beads: issue tracker that coding agents use as memory (bd) | script | winget |
| `backlog-md` | Backlog.md: Markdown task board inside a Git repository (backlog) | npm | npm |
| `rulesync` | rulesync: one set of rules, written out for each coding agent | npm | npm |
| `cq` | cq: shared knowledge store so agents avoid known mistakes | go | scoop |
| `apm` | APM: Microsoft package manager for agent configuration | script | winget |
| `peekaboo` | Peekaboo: screenshots and UI automation for agents (macOS 15+) |  |  |
| `agent-desktop` | agent-desktop: Vercel CLI that lets agents read and use desktop apps through accessibility | npm | npm |
| `cua-driver` | Cua Driver: background computer use for agents without taking over the mouse (CLI and MCP; telemetry switched off by aiup) | script | script |
| `deskdive` | DeskDive: open-source desktop control for any model, with an MCP server (drives your real mouse and pauses when you touch it) | script | script |
| `codexbar` | CodexBar: menu bar view of coding agent limits and usage (macOS 14+) | aur |  |
| `coderabbit` | CodeRabbit CLI: AI code review in the terminal (account required) | script | script |
| `ccstatusline` | ccstatusline: custom status line for Claude Code | npm | npm |
| `bmad` | BMAD Method: spec-driven agile workflow kit for coding agents | npm | npm |
| `basic-memory` | Basic Memory: local Markdown memory for agents, served over MCP | uv | uv |

## 🖥️ Agent workspaces (`workspaces`)

Desktop apps that run and manage coding agents

| Id | Label | Linux | Windows |
|---|---|---|---|
| `t3-code` | T3 Code: desktop hub that drives Codex/Claude/Grok/OpenCode | aur | winget |
| `t3-nightly` | T3 Code Nightly: desktop hub (nightly build) | aur |  |
| `opencode-desktop` | OpenCode desktop client | aur | winget |
| `hermes-desktop` | Hermes Desktop: official Nous GUI for the same agent as the Hermes CLI | aur |  |
| `amp-app` | Amp desktop app: agent environment (macOS 26+) |  |  |
| `factory-app` | Factory desktop: native interface for Factory Droids |  | winget |
| `antigravity-app` | Google Antigravity 2: agent orchestration hub app | aur | winget |
| `cline-app` | Cline desktop app: coding agent | aur | winget |
| `kiro-crew` | KiroCrew: multi-agent development workspace | aur |  |
| `zcode` | ZCode: Z.ai agentic development environment | aur | winget |
| `zed-delta` | Delta: multiplayer coding with agents (Apple silicon, macOS 13+) |  |  |
| `openchamber` | OpenChamber: desktop app for the OpenCode agent | aur |  |
| `aionui` | AionUi: desktop app for Claude Code, Codex, OpenCode and other agents | aur | winget |
| `openwork` | OpenWork: open-source desktop cowork app built on OpenCode | aur | winget |
| `goose-app` | Goose desktop: app for the Goose agent | aur |  |

## 🎛️ Agent orchestrators (`orchestrators`)

Run several coding agents side by side, often one git worktree each

| Id | Label | Linux | Windows |
|---|---|---|---|
| `conductor` | Conductor: run parallel Claude Code/Codex agents in worktrees |  |  |
| `emdash` | Emdash: run multiple coding agents in parallel | aur | winget |
| `superset` | Paradev (formerly Superset): workspace for running coding agents side by side | aur |  |
| `claude-squad` | Claude Squad: run several agents in tmux and git worktrees (cs) | script |  |
| `agent-deck` | Agent Deck: one terminal UI for many coding agent sessions | script |  |
| `git-gtr` | git-gtr: CodeRabbit git worktree runner for parallel agents (gtr) |  |  |
| `worktrunk` | Worktrunk: git worktrees for parallel agent work (wt) | pacman |  |
| `nimbalyst` | Nimbalyst: visual workspace for Codex and Claude Code |  | winget |
| `commander` | Commander: AI agent operator app (macOS 15+) |  |  |
| `orca` | Orca: desktop app that runs many coding agents side by side | aur | winget |
| `herdr` | herdr: terminal app that hosts and switches between many coding agents | brew |  |
| `paseo` | Paseo: run and watch coding agents from desktop and phone | aur | winget |
| `happy` | Happy: phone and web client for Claude Code, Codex and Grok sessions | npm | npm |
| `ruflo` | Ruflo (formerly Claude Flow): multi-agent swarms for Claude Code and other agents | npm | npm |
| `agent-of-empires` | Agent of Empires: terminal and web app for many Claude Code and OpenCode sessions (aoe) | brew |  |
| `cao` | CLI Agent Orchestrator: AWS Labs tool that runs several agents in tmux (cao) | uv |  |
| `gastown` | Gas Town: workspace manager for many coding agents (gt) | aur |  |
| `supacode` | Supacode: command center for coding agents in git worktrees (macOS 26+) |  |  |

## ✏️ Code editors (`editors`)

Places you type code

| Id | Label | Linux | Windows |
|---|---|---|---|
| `vscode` | Visual Studio Code | apt | winget |
| `vscode-insiders` | VS Code Insiders | apt | winget |
| `cursor-ide` | Cursor IDE app | aur | winget |
| `zed` | Zed editor app | script | winget |
| `antigravity-ide` | Google Antigravity IDE | aur | winget |
| `devin-desktop` | Devin Desktop: agentic IDE (formerly Windsurf) | apt | winget |
| `kiro-ide` | Kiro IDE: spec-driven agentic IDE (distinct from Kiro CLI) | aur | winget |
| `jetbrains-air` | JetBrains Air: agentic development environment | aur | winget |
| `trae` | Trae: AI IDE from ByteDance | aur | winget |
| `codebuddy-ide` | CodeBuddy IDE: Tencent AI IDE |  | winget |
| `positron` | Positron: Posit data science IDE with a built-in AI assistant | aur | winget |
| `vscodium` | VSCodium: VS Code built without Microsoft telemetry (codium) | aur | winget |

## ⌨️ Terminals (`terminals`)

Places you run commands

| Id | Label | Linux | Windows |
|---|---|---|---|
| `cmux` | cmux: terminal for running coding agents (not an agent itself) |  |  |
| `warp-app` | Warp terminal (desktop; distinct from Warp Agent CLI) | apt | winget |
| `ghostty` | Ghostty terminal | pacman |  |
| `iterm2` | iTerm2 terminal |  |  |
| `kitty` | kitty: GPU-based terminal | script |  |
| `rio` | Rio: GPU-accelerated terminal | pacman | winget |
| `tabby-terminal` | Tabby: terminal and SSH client | aur | winget |
| `kaku` | Kaku: terminal tuned for working with AI agents |  |  |

## 🧩 MCP tools (`mcp`)

Tools to run, test and connect MCP servers

| Id | Label | Linux | Windows |
|---|---|---|---|
| `mcp-inspector` | MCP Inspector: visual testing tool for MCP servers | npm | npm |
| `ctx7` | Context7 CLI (ctx7): current library docs for agents | npm | npm |
| `mcp-proxy` | mcp-proxy: bridge stdio and HTTP MCP transports | uv | uv |
| `mcp-remote` | mcp-remote: connect local MCP clients to remote servers that use OAuth | npm | npm |
| `mcpc` | mcpc: Apify command-line MCP client | npm | npm |
| `supergateway` | Supergateway: serve stdio MCP servers over SSE or WebSocket | npm | npm |
| `toolhive-studio` | ToolHive: desktop app to install and run MCP servers (macOS 13+) | aur |  |
| `thv` | ToolHive CLI (thv): run and manage MCP servers from the terminal | go | winget |
| `mcpd` | mcpd: Mozilla.ai tool to define and run MCP servers from one config file | brew |  |
| `mcporter` | MCPorter: call MCP servers from the terminal or TypeScript | npm | npm |
| `github-mcp-server` | GitHub MCP Server: GitHub tools for AI clients | aur | scoop |
| `mcp-toolbox` | MCP Toolbox: Google MCP server for databases (toolbox) | npm | scoop |
| `mcp-publisher` | MCP Publisher: publish servers to the official MCP Registry | aur |  |
| `serena` | Serena: MCP server for symbol-level code search and editing | uv | uv |
| `spannercg` | SpannerCG: Google code graph for coding agents, served from Cloud Spanner or local Spanner Omni (CLI and MCP) | npm | npm |
| `fastmcp` | FastMCP: Python framework and CLI to build, run and inspect MCP servers | uv | uv |
| `terraform-mcp` | Terraform MCP Server: HashiCorp MCP server for Terraform and its registry | brew |  |
| `mcp-grafana` | Grafana MCP: Grafana MCP server for dashboards, metrics and logs | brew | go |
| `kubernetes-mcp` | Kubernetes MCP Server: MCP server for Kubernetes and OpenShift clusters | npm | npm |

## 🛡️ Sandboxes (`sandboxes`)

Containers, VMs and sandboxes for running agents apart from your files

| Id | Label | Linux | Windows |
|---|---|---|---|
| `srt` | Sandbox Runtime (srt): Anthropic file and network sandbox for agents | npm | npm |
| `container` | Apple container: Linux containers in lightweight VMs (Apple silicon, macOS 26+) |  |  |
| `orbstack` | OrbStack: Docker containers and Linux machines (macOS 14+) |  |  |
| `sbx` | Docker Sandboxes (sbx): run coding agents in isolated sandboxes (Apple silicon, macOS 14+) | apt | winget |
| `daytona` | Daytona CLI: manage cloud sandboxes for AI-generated code (account required) |  |  |
| `e2b` | E2B CLI: manage cloud sandboxes and templates (account required) | npm | npm |
| `openshell` | OpenShell: NVIDIA private runtime for autonomous agents (early release) | script |  |
| `lume` | Lume: macOS and Linux VMs for agents, from Cua (Apple silicon, macOS 15+) |  |  |
| `arcbox` | ArcBox: containers, Linux VMs and agent sandboxes (Apple silicon, macOS 15+) |  |  |
| `microsandbox` | microsandbox: run untrusted code in local microVMs (msb, Apple silicon) | uv | winget |
| `nono` | nono: kernel-level sandbox for agents (Seatbelt on macOS, Landlock on Linux) | brew |  |
| `devcontainer` | Dev Containers CLI: build and run dev containers from devcontainer.json | npm | npm |
| `podman` | Podman: daemonless containers (runs a Linux VM on macOS) | pacman | winget |
| `podman-desktop` | Podman Desktop: desktop app for containers and Kubernetes | flatpak | winget |
| `lima` | Lima: Linux VMs with file sharing and port forwarding (limactl) | brew | winget |
| `colima` | Colima: container runtime on top of Lima | brew |  |

## 🔌 ACP adapters (`adapters`)

Connect agents to editors and scripts over the Agent Client Protocol

| Id | Label | Linux | Windows |
|---|---|---|---|
| `pi-acp` | Pi ACP adapter (pi-acp, community) for T3 Code and editors | npm | npm |
| `claude-acp` | Claude Agent ACP adapter (@agentclientprotocol/claude-agent-acp) for Zed / editors | npm | npm |
| `codex-acp` | Codex ACP adapter (@agentclientprotocol/codex-acp) for Zed / editors | npm | npm |
| `amp-acp` | Amp ACP adapter (amp-acp, community) for Zed and editors | npm | npm |
| `acpx` | acpx: headless ACP client for driving agents from scripts | npm | npm |
| `fast-agent` | fast-agent: MCP-native agent framework that also runs over ACP | uv | uv |

## 💬 Chat assistants (`chat`)

Cloud chat apps

| Id | Label | Linux | Windows |
|---|---|---|---|
| `chatgpt` | ChatGPT desktop app (includes Codex) | apt | winget |
| `claude-app` | Claude desktop app (not Claude Code CLI) | apt | winget |
| `copilot-app` | GitHub Copilot native desktop app | aur | winget |
| `perplexity` | Perplexity desktop (Personal Computer agent, macOS 15+) | apt |  |
| `gemini-app` | Google Gemini desktop app (macOS 15+) |  | winget |
| `cherry-studio` | Cherry Studio: multi-provider LLM desktop client | aur | winget |
| `msty-studio` | Msty Studio: local and online model desktop app | aur |  |
| `boltai` | BoltAI: native macOS AI chat client |  |  |
| `chatbox` | Chatbox: multi-provider AI chat desktop app | aur | winget |
| `lobehub` | LobeHub: open-source AI chat/agent desktop app | aur | winget |
| `poe` | Poe: Quora chat app with models from many providers |  | winget |
| `deepchat` | DeepChat: desktop chat app for cloud and local models, with MCP support | aur | winget |

## 🌐 AI browsers (`browsers`)

AI browsers, and command-line tools that let agents drive a browser

| Id | Label | Linux | Windows |
|---|---|---|---|
| `dia` | Dia: AI browser from The Browser Company (macOS 14+) |  |  |
| `comet` | Comet: Perplexity browser with a built-in assistant |  | winget |
| `browseros` | BrowserOS: open-source agentic browser | aur | winget |
| `agent-browser` | agent-browser: Vercel browser automation CLI for coding agents | npm | npm |
| `agent-browser-chrome` | agent-browser Chrome: keeps the Chrome for Testing build that agent-browser drives current | vendor | vendor |
| `browser-use` | Browser Use: lets an agent drive your own Chrome from the terminal | uv | uv |

## ⚡ Automation (`automation`)

General-purpose agents and workflow automation

| Id | Label | Linux | Windows |
|---|---|---|---|
| `hermes` | Hermes Agent: Nous Research | vendor | vendor |
| `grokbot` | Grok Bot: xAI teammates that work across your apps | apt | winget |
| `manus` | Manus Studio: Manus agent for tasks on your computer |  | winget |
| `langflow` | Langflow Desktop: low-code AI workflow builder | uv | winget |
| `docker-agent` | Docker Agent: build and run AI agents from a config file | aur | winget |

## 🧠 Local model runtimes (`local-ai`)

Model runtimes and servers that run on your computer

| Id | Label | Linux | Windows |
|---|---|---|---|
| `ollama` | Ollama local-model CLI | script | winget |
| `mlx` | MLX: Apple Silicon engine for running local AI (not a chat app) |  |  |
| `mlx-lm` | mlx-lm: chat/generate/serve local LLMs on Apple Silicon using MLX | uv |  |
| `llama-cpp` | llama.cpp: local LLM inference engine and server | brew | winget |
| `localai` | LocalAI: OpenAI-compatible local inference server | aur |  |
| `ramalama` | RamaLama: run local models via containers | pacman | uv |
| `mlx-vlm` | mlx-vlm: vision-language models on Apple Silicon via MLX | uv |  |
| `hf` | Hugging Face CLI (hf): model download and hub management | script | script |
| `apfel` | apfel: Apple Intelligence from the command line, with an OpenAI-compatible server (macOS 26+) |  |  |
| `rapid-mlx` | Rapid-MLX: local MLX inference server with an OpenAI-compatible API (macOS 14+) |  |  |
| `tei` | Text Embeddings Inference: Hugging Face embeddings server | brew |  |
| `shimmy` | Shimmy: small OpenAI-compatible server for GGUF models | cargo | cargo |
| `gollama` | Gollama: manage Ollama models in a terminal UI | go |  |
| `llmfit` | llmfit: find which models run on your hardware | brew | scoop |
| `mlx-knife` | MLX Knife (mlxk): manage and run MLX models |  |  |
| `vllm-metal` | vLLM Metal: vLLM inference server on Apple silicon (macOS 15+, large install) |  |  |
| `omlx` | oMLX: MLX inference server with batching and an SSD cache (macOS 15+, builds from source) |  |  |
| `splash` | Splash: Inco AI local inference engine for coding agents (M3 or newer, macOS 26.4+) |  |  |
| `mlx-serve-cli` | mlx-serve: the MLX-Serve model server without the app (macOS 26.2+) |  |  |
| `foundry-local` | Foundry Local: Microsoft CLI for running models locally (preview, macOS 15+) |  | winget |
| `llama-swap` | llama-swap: swap models behind one OpenAI-compatible endpoint | brew | winget |
| `cactus` | Cactus: on-device AI inference CLI (Apple silicon, macOS 14+) |  |  |

## 💻 Local model apps (`local-apps`)

Desktop apps for running models on your computer

| Id | Label | Linux | Windows |
|---|---|---|---|
| `lm-studio` | LM Studio: local LLM desktop app | aur | winget |
| `jan` | Jan: local ChatGPT-style app | flatpak | winget |
| `ollama-app` | Ollama desktop app |  | winget |
| `screenpipe` | screenpipe: local screen/audio capture (official stable DMG updater) | npm | npm |
| `llama-app` | Llama: official local LLM menu-bar app |  |  |
| `osaurus` | Osaurus: MLX-based local LLM server app (macOS 15+) |  |  |
| `open-webui` | Open WebUI: self-hosted chat UI for Ollama/OpenAI-compatible APIs (Python 3.11–3.12) | uv | uv |
| `vmlx` | vMLX: run local models on Apple silicon (macOS 14+) |  |  |
| `swama` | Swama: MLX model runtime app (macOS 15+) |  |  |
| `nativ` | Nativ: run models locally (macOS 26+) |  |  |
| `dayflow` | Dayflow: a timeline of your day from your screen activity (macOS 14+) |  |  |
| `mlx-serve` | MLX-Serve: local model server app with OpenAI and Anthropic APIs (macOS 26+) |  |  |
| `nvidia-pair` | NVIDIA PAIR: share local inference across your computers (macOS 13+) |  |  |
| `unsloth` | Unsloth Studio: run and fine-tune models locally (beta, Apple silicon) | script | winget |
| `lm-studio-bionic` | Bionic: LM Studio agent that works with open models (Apple silicon) | aur | winget |

## 🎙️ Voice and dictation (`voice`)

Dictation, transcription, meeting notes and speech

| Id | Label | Linux | Windows |
|---|---|---|---|
| `macwhisper` | MacWhisper: local speech-to-text |  |  |
| `whisper-cpp` | whisper.cpp local speech-to-text engine (model files are separate) | pacman | scoop |
| `superwhisper` | Superwhisper: AI dictation and LLM reformatting; vendor licensing applies |  | winget |
| `buzz` | Buzz: audio transcription and translation; models downloaded separately | flatpak | winget |
| `whisperkit` | WhisperKit CLI: Argmax on-device speech recognition (models separate) |  |  |
| `handy` | Handy: open-source local speech-to-text dictation | aur | winget |
| `voiceink` | VoiceInk: local AI dictation (macOS 15+) |  |  |
| `wispr-flow` | Wispr Flow: AI dictation; vendor account required |  | winget |
| `fluidvoice` | FluidVoice: open-source offline dictation (macOS 15+) |  |  |
| `spokenly` | Spokenly: dictation with local and cloud models | aur |  |
| `typeless` | Typeless: cloud AI dictation that drops filler words |  | winget |
| `hex` | Hex: open-source push-to-talk dictation (Apple silicon, macOS 15+) | aur |  |
| `amical` | Amical: open-source local dictation and notes |  |  |
| `openwhispr` | OpenWhispr: open-source dictation with local or cloud models | aur | winget |
| `aqua-voice` | Aqua Voice: cloud voice typing |  |  |
| `monologue` | Monologue: AI dictation from Every (macOS 14+) |  |  |
| `granola` | Granola: AI meeting notes without a bot in the call |  | winget |
| `meetily` | Meetily: open-source local meeting transcription | aur |  |
| `anarlog` | Anarlog: open-source local meeting notes, formerly Hyprnote (macOS 15+) |  |  |
| `mlx-audio` | mlx-audio: speech-to-text and text-to-speech on Apple silicon |  |  |
| `parakeet-mlx` | parakeet-mlx: NVIDIA Parakeet transcription on MLX |  |  |
| `piper` | Piper: fast local text-to-speech | uv | uv |
| `pocket-tts` | Pocket TTS: Kyutai text-to-speech that runs on the CPU | uv | uv |
| `speech-swift` | speech-swift: on-device transcription, speech and speaker labels (Apple silicon, macOS 15+) |  |  |

## 🎨 Image and video AI (`image-gen`)

AI apps and tools that generate or edit images and video

| Id | Label | Linux | Windows |
|---|---|---|---|
| `draw-things` | Draw Things: local AI image generation; models downloaded separately |  |  |
| `stability-matrix` | Stability Matrix: Stable Diffusion package manager and inference UI | aur |  |
| `mochi-diffusion` | Mochi Diffusion: native Core ML Stable Diffusion (macOS 15+) |  |  |
| `comfyui` | Comfy Desktop: official ComfyUI app for image, video and audio generation (Apple silicon) | uv | winget |
| `ltx-desktop` | LTX Desktop: Lightricks video generation on your Mac |  |  |
| `mflux` | mflux: FLUX image generation on MLX | uv |  |
| `tripo-cli` | Tripo CLI: make 3D models with Tripo's paid API from the terminal or as an MCP server | npm | npm |

## 🎬 Creative apps (`media`)

Editors and recorders for video, images, audio and 3D, where AI is not the main feature

| Id | Label | Linux | Windows |
|---|---|---|---|
| `remotion` | Remotion CLI: React video tooling (@remotion/cli); projects need matching local dependencies | npm | npm |
| `audacity` | Audacity: audio editing and recording | pacman | winget |
| `obs` | OBS Studio: recording and streaming | flatpak | winget |
| `blender` | Blender: 3D modeling, animation, and rendering | pacman | winget |
| `losslesscut` | LosslessCut: lossless audio/video trimming | snap | winget |
| `handbrake-app` | HandBrake: desktop video transcoding | flatpak | winget |
| `shotcut` | Shotcut: video editing | flatpak | winget |
| `kdenlive` | Kdenlive: non-linear video editing | flatpak | winget |
| `krita` | Krita: digital painting and illustration (media utility; AI plugins are separate) | pacman | winget |
| `inkscape` | Inkscape: vector graphics and SVG editing | flatpak | winget |
| `gimp` | GIMP: open-source image editor | flatpak | winget |
| `cap` | Cap: open-source screen recorder | aur | winget |

## 🎞️ Media tools (`media-tools`)

Command-line tools for converting and downloading media

| Id | Label | Linux | Windows |
|---|---|---|---|
| `ffmpeg` | FFmpeg: audio/video conversion and encoding | pacman | winget |
| `imagemagick` | ImageMagick: command-line image conversion and processing (magick) | pacman | winget |
| `yt-dlp` | yt-dlp: command-line audio/video downloads | uv | winget |
| `vips` | libvips: efficient image processing CLI/library | pacman | winget |
| `sox-ng` | SoX NG: maintained SoX fork for command-line audio processing (replaces sox) | pacman | winget |
| `mkvtoolnix` | MKVToolNix: Matroska video tools (mkvmerge) | apt | winget |

## 🔧 AI utilities (`llm-utils`)

Command-line LLM tools, and converters that turn files into text for models

| Id | Label | Linux | Windows |
|---|---|---|---|
| `llm` | llm: Simon Willison Unix LLM CLI | uv | uv |
| `fabric` | fabric-ai: Daniel Miessler prompt-pattern CLI | script | script |
| `sgpt` | shell-gpt (sgpt) via uv | uv | uv |
| `repomix` | Repomix: pack a repository into one AI-friendly file | npm | npm |
| `markitdown` | MarkItDown: Microsoft file-to-Markdown converter for LLMs | uv | uv |
| `docling` | Docling: turn PDFs and office documents into text for models (large install) | uv | uv |
| `pandoc` | Pandoc: convert between document formats | pacman | winget |
| `defuddle` | Defuddle: pull the main content of a web page as Markdown | npm | npm |
| `oracle` | Oracle: send prompts and files to a second model for review (API key required) | npm | npm |
| `rtk` | RTK: cut the tokens dev commands send to agents | script | winget |
| `promptfoo` | promptfoo: test and red-team LLM prompts locally | npm | npm |
| `ttok` | ttok: count and trim tokens from the command line | uv | uv |
| `inspect-ai` | Inspect: UK AISI framework for running model evals (inspect) | uv | uv |
| `garak` | garak: NVIDIA scanner for LLM vulnerabilities (large install) | uv | uv |
| `marker` | Marker: convert PDFs to Markdown (large install) | uv | uv |

## 🛠️ Developer tools (`dev-utils`)

Development, search, data, and deployment utilities

| Id | Label | Linux | Windows |
|---|---|---|---|
| `gh` | GitHub CLI | pacman | winget |
| `wrangler` | Cloudflare Workers CLI: official npm package (wrangler) | npm | npm |
| `jq` | jq command-line JSON processor | pacman | winget |
| `yq` | yq command-line YAML, JSON, XML, CSV, and properties processor | pacman | winget |
| `ripgrep` | ripgrep fast recursive search (rg) | pacman | winget |
| `fd` | fd fast, user-friendly find replacement | pacman | winget |
| `just` | just project command runner | pacman | winget |
| `shellcheck` | ShellCheck shell-script static analyzer | pacman | winget |
| `actionlint` | actionlint GitHub Actions workflow checker | pacman | winget |
| `ast-grep` | ast-grep: structural code search and rewrite (sg) | pacman | winget |
| `tmux` | tmux: terminal multiplexer | pacman |  |
| `supabase` | Supabase CLI: local Postgres development and deploys | npm | scoop |
| `vercel` | Vercel CLI: deploy and manage Vercel projects | npm | npm |
| `android-cli` | Android CLI: Google tool for Android development with agents (android) | aur | winget |
| `zellij` | Zellij: terminal workspace and multiplexer | pacman | winget |
| `tailscale` | Tailscale: private WireGuard network between your computers | pacman | vendor |

## 🍺 Other packages (`homebrew`)

Homebrew extras outside the managed catalog, plus a short recommended list

| Child | What |
|---|---|
| `casks` | GUI apps Homebrew already installed on your Mac |
| `fonts` | Font casks from Homebrew |
| `formulae` | CLI formulae Homebrew already installed on your Mac |
| `libraries` | Libraries Homebrew already installed on your Mac |
| `recommended` | Optional packages listed below. These suggestions are separate from the managed tools. |
| `available` | Formulae and non-font casks available from your installed Homebrew taps |

Recommended extras:

| Type | Id | Label |
|---|---|---|
| cask | `raycast` | Raycast launcher |
| cask | `obsidian` | Obsidian notes |
| cask | `docker` | Docker Desktop |
| cask | `linear` | Linear issue tracker |
| cask | `notion` | Notion |
| cask | `copilot-cli` | GitHub Copilot CLI (Homebrew cask) |
| cask | `cursor-cli` | Cursor Agent CLI cask |
| cask | `claude-code` | Claude Code cask |
| cask | `warp-agent-cli` | Warp Agent CLI cask |
| cask | `coderabbit` | CodeRabbit AI review |
| cask | `auto-claude` | Auto Claude |
| cask | `monet` | Monet: mission control for coding agents |
| cask | `ollamac` | Ollamac local chat |
| cask | `notesollama` | NotesOllama |
| cask | `tableplus` | TablePlus database GUI |
| cask | `postman` | Postman API client |
| cask | `insomnia` | Insomnia API client |
| cask | `1password` | 1Password |
| cask | `secretive` | Secretive SSH keys |
| cask | `stats` | Stats menu-bar monitors |
| cask | `iina` | IINA media player |
| cask | `neovide` | Neovide (Neovim GUI) |
| cask | `fork` | Fork git client |
| cask | `sublime-merge` | Sublime Merge |
| cask | `figma` | Figma |
| cask | `brave-browser` | Brave Browser |
| cask | `firefox` | Firefox |
| cask | `utm` | UTM virtual machines |
| formula | `jq` | jq JSON processor |
| formula | `neovim` | Neovim |
| formula | `go` | Go language |
| formula | `cmake` | CMake |
| formula | `ninja` | Ninja build |
| formula | `tree` | tree directory listing |
| formula | `watch` | watch repeating command |
| formula | `wget` | wget |
| formula | `curl` | curl |
| formula | `ripgrep` | ripgrep (rg) |
| formula | `fd` | fd file finder |
| formula | `starship` | Starship prompt |
| formula | `eza` | eza (ls) |
| formula | `bat` | bat (cat) |
| formula | `git-delta` | delta git pager |
| formula | `gh` | Homebrew formula gh |
| formula | `git` | git |
| formula | `lazygit` | lazygit |
| formula | `helix` | Helix editor |
| formula | `direnv` | direnv |
| formula | `just` | just command runner |
| formula | `yarn` | yarn |
| formula | `podman` | Podman |
| formula | `kubectl` | kubectl |
| formula | `helm` | Helm |
| formula | `terraform` | Terraform |

