# Contributing docs

Start here, then pick the page for what you want to do. The top-level
[CONTRIBUTING.md](../../CONTRIBUTING.md) has build, test and PR conventions.

## Getting started

- [Your first pull request in 10 minutes](FIRST_PR.md)
- [Architecture tour](architecture.md): crates, the path of one message, security boundaries, where tests live, how to add a tool, route, eval, UI string or channel
- [Starter issues](starter-issues.md)
- [Avoiding merge conflicts in shared files](avoiding-merge-conflicts.md)
- [Keeping debug and test builds light on memory](build-memory.md)

## Adding things

- [Writing a channel adapter](writing-a-channel.md)
- [Adding a coding CLI adapter](adding-cli-engine.md)
- [Writing a goal recipe](writing-a-recipe.md): "Start from a goal" recipes are data
- [Adding a language to the desktop app](adding-a-language.md)
- [Translation glossary](translation-glossary.md)
- [Translating the user guide](translating-the-guide.md)
- [The documentation website](docs-site.md): preview it locally and how it is published

## Evaluations and safety

- [Adding prompt-injection and safety eval scenarios](eval-scenarios.md)
- [Turn a model run into a regression scenario](eval-record-replay.md)
- [Opt-in model comparison runner](eval-nightly.md)
- [Secret scanning and test fixtures](secret-scanning.md)

## Maintainers

- [Maintaining: triage and merge guide](MAINTAINING.md)
- [Dependency hygiene policy](dependencies.md): Dependabot cooldowns, weekly audits, advisory expiry dates, and licence notices
- [Releasing Praxi-Bot](releasing.md)
- [Windows code signing: rehearsal pipeline and provider-neutral setup](code-signing.md)
- [The Windows installer: look, texts, preview and CI checks](installer.md)
- [Reading CI timing reports](ci-report.md) and the [November 2026 findings](ci-report-2026-11.md)

## Related

- [Security model (user-facing)](../guide/security.md) and [SECURITY.md](../../SECURITY.md)
- [Evals README](../../evals/README.md)
