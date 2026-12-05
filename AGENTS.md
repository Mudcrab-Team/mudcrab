# Development fork

Follow the inherited workspace instructions, [upstream contributor guide](CONTRIBUTING.md) and [AI contribution policy](docs/AI_POLICY.md).

- Use [the audit](docs/modern/DEVELOPMENT_REPORT.md), [roadmap](docs/modern/ROADMAP.md), [project checklist](docs/modern/TODO.md) and [feature registry](docs/modern/FEATURES.md) to check evidence and choose work.
- Use the existing Rust, Bevy and wgpu stack and follow the ownership in [the architecture manifest](tools/architecture_manifest/README.md).
- Keep original fixtures independent of Skyrim and installed mods. Keep local asset inputs, converted packs and user paths out of commits and CI artifacts.
- Preserve upstream notices and check [mod integration records](docs/modern/MOD_INTEGRATION.md) before adopting third-party code or assets.
- Follow [the testing guide](docs/modern/TESTING.md) and record what was run and what remains unverified. Use focused commits with AI attribution where applicable.
