<p align="center">
  <img alt="Vanora logo" src="src/modes/interactive/assets/vanora-logo.png" width="128">
</p>
<p align="center">
  <a href="https://discord.com/invite/3cU7Bz4UPx"><img alt="Discord" src="https://img.shields.io/badge/discord-community-5865F2?style=flat-square&logo=discord&logoColor=white" /></a>
  <a href="https://www.npmjs.com/package/vanora"><img alt="npm" src="https://img.shields.io/npm/v/vanora?style=flat-square&logo=npm&logoColor=white" /></a>
</p>

> New issues and PRs from new contributors are closed automatically. Maintainers review closed submissions daily. See [CONTRIBUTING.md](https://github.com/earendil-works/pi/blob/main/CONTRIBUTING.md).

# Vanora

Vanora is an extensible coding agent based on [Vanora](https://github.com/earendil-works/pi).

Adapt Vanora to your workflows, not the other way around. Customize Vanora with [extensions](docs/extensions.md), [skills](docs/skills.md), [prompt templates](docs/prompt-templates.md), and [themes](docs/themes.md). Bundle them as [Vanora packages](docs/packages.md) and share via npm or git.

Interactive Vanora uses an [orchestrator](docs/orchestration.md) to split requests into tasks and schedule persistent child agents, with planning delegated to a planner role. Each task starts from a user-confirmed expectation and ends when the user approves its reviewed delivery. Orchestration follows normal tool selection: filtering out `orchestrator_task_create` with `--tools` or `--exclude-tools` leaves an ordinary agent session.

Use Vanora [interactively](docs/usage.md), automate it in [print or JSON mode](docs/cli.md), control it over [RPC](docs/rpc.md), or build apps with the [Vanora TypeScript SDK](docs/sdk.md). See [OpenClaw](https://github.com/OpenClaw/OpenClaw) for a real-world integration.

## Getting started

Vanora requires Node.js 22.19 or newer. Install a published npm release with:

```bash
npm install -g --ignore-scripts vanora
```

The only public npm package is `vanora`. It includes the SDK and module APIs such as `vanora/ai`, `vanora/tui`, and `vanora/codemode`. Dependency lifecycle scripts are not required.

Configuration lives in `~/.vanora/agent` and `.vanora/`; Vanora configuration is not read or migrated. Vanora installers and remote Nix releases do not install Vanora. See the [quickstart](docs/quickstart.md#1-install-vanora) for local Nix installation.

Start Vanora in the directory where you want it to work:

```bash
cd /path/to/project
vanora
```

For a built-in AI provider, run `/login` inside Vanora to connect a subscription or API key. Then give Vanora a task.

See the [documentation](docs/index.md) for full setup and usage instructions.

## Share your OSS coding agent sessions

If you use Vanora for open source work, please share your coding agent sessions.

Public OSS session data helps improve models, prompts, tools, and evaluations using real development workflows.

For the full explanation, see [this post on X](https://x.com/badlogicgames/status/2037811643774652911).

To publish sessions, use [`badlogic/pi-share-hf`](https://github.com/badlogic/pi-share-hf) using a Hugging Face account and the Hugging Face CLI.

- [Demo video](https://x.com/badlogicgames/status/2041151967695634619) on how to publish Vanora sessions
- Published Vanora development sessions: [`badlogicgames/vanora-mono` on Hugging Face](https://huggingface.co/datasets/badlogicgames/pi-mono).

## Development

Clone the repository, install its dependencies, and run Vanora from source:

```bash
cd /path/to/vanora-checkout
npm install --ignore-scripts
./vanora-test.sh
```

`vanora-test.sh` can be called from any directory and preserves the caller's working directory.

Before submitting changes, run:

```bash
npm run check
./test.sh
```

Read [CONTRIBUTING.md](https://github.com/earendil-works/pi/blob/main/CONTRIBUTING.md) before opening an issue or pull request. It defines the contribution gate, issue quality bar, and required checks. Read [AGENTS.md](https://github.com/earendil-works/pi/blob/main/AGENTS.md) for repository-specific implementation, testing, dependency, and release rules.

## License

MIT
