# Mudcrab Architecture & Roadmap

An open-source engine reimplementation for **The Elder Scrolls V: Skyrim (Special Edition)** (and extensible for Creation Engine / Gamebryo titles like Morrowind / Oblivion) built in **Rust** using the **Bevy Engine**.

Inspired by project initiatives like OpenMW (OpenMorrowind), Mudcrab aims to provide a modern, multithreaded, high-performance runtime for Bethesda engine assets.

---

## 1. Core Architecture Overview

```
                          ┌───────────────────────────┐
                          │   Original Skyrim Assets  │
                          │ (.esm, .esp, .bsa, .nif)  │
                          └─────────────┬─────────────┘
                                        │
                                        ▼ (Offline Transpilation Pipeline)
┌─────────────────────────────────────────────────────────────────────────────┐
│                    Modern Converted Asset Storage                           │
│  ┌──────────────────────────┬──────────────────────┬─────────────────────┐  │
│  │   glTF 2.0 (.glb)        │   KTX2 Textures      │   SQLite 3 Database │  │
│  │   (mesh_tools Exporter)  │   (basis-universal)  │   (R-Tree + rkyv)   │  │
│  └──────────────────────────┴──────────────────────┴─────────────────────┘  │
└────────────────────────────────────────┬────────────────────────────────────┘
                                         │ (Instant Memory Mapped / Multi-threaded Streaming)
                                         ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│                    Mudcrab Bevy Engine Runtime (ECS)                     │
│  ┌──────────────────────────┬──────────────────────┬─────────────────────┐  │
│  │   Vercidium Instanced    │   WebGPU / Vulkan    │   Luau (mlua) JIT   │  │
│  │   Indirect Render Pool   │   Bevy 0.19 bsn! UI  │  (Web API + Sandbox)│  │
│  └──────────────────────────┴──────────────────────┴─────────────────────┘  │
└─────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Workspace Crate Architecture

On `main` (2026-12-01), the Cargo workspace has **7 crates**:

```
Mudcrab/
├── Cargo.toml                  # Workspace Root Manifest
├── crates/
│   ├── launcher/       # UI App (Setup Wizard, Mod Manager, Launcher)
│   ├── converter/      # Converter Pipeline (.nif ➔ .glb, .dds ➔ KTX2, .esm ➔ SQLite, .pex ➔ Luau)
│   ├── shared/         # Versioned database/cache contracts shared by converter and engine (no Bevy)
│   ├── retail-rules/   # Pure retail Skyrim rules, proved with Kani (no Bevy)
│   ├── engine/         # Bevy Game Engine Runtime (Render Pipeline, Physics, Streaming, Papyrus host, ECS Systems)
│   ├── mo2/            # Read-only Mod Organizer 2 instance and profile resolution
│   └── dummy-content/  # Synthetic fixture generator (isolated, see ADR-0001)
```

| Crate Name          | Binary / Crate Type | Key Responsibilities                                                                                                            |
| :------------------ | :------------------ | :------------------------------------------------------------------------------------------------------------------------------ |
| **`launcher`**      | GUI Executable      | First-run setup wizard, game path detection, built-in mod manager UI, triggers converter progress bar, and launches the engine. |
| **`converter`**     | Library & CLI       | Heavy transformation logic (`mesh_tools`, `basis-universal`, `ddsfile`, `nom` parsers). Invoked directly by `launcher`.         |
| **`shared`**        | Library             | Stable `rkyv` cache structures, schema versions, and converter/runtime data contracts. |
| **`retail-rules`**  | Library             | Pure retail rules (no Bevy, no GPU types) with Kani proofs. |
| **`engine`**        | Library & Game Executable | Bevy 0.19 runtime (`wgpu`, `rusqlite`, `bevy_rapier3d`). One library crate with about 209,000 lines; the Papyrus host still lives here. |
| **`mo2`**           | Library             | Read-only Mod Organizer 2 instance and profile resolution. |
| **`dummy-content`** | Library             | Synthetic test fixtures, isolated from the shipped crates. |

The engine crate is not split yet. [ADR-0016](../../adr/0016-modular-engine-systems.md)
(**accepted in part**, 2026-12-04) sets the system API rules, the five crate layers, and the
direction rules. The full crate list beyond phase 3 stays **proposed** and not final, with the
phases in [modular-migration.md](modular-migration.md). The accepted phase 3 crates are
`script-api` and `scripting`, for a pure-Rust Papyrus VM. No Luau code moves into them.

---

## 3. Modder Developer Experience (DX) & Type Safety

Mudcrab prioritizes a modern, developer-friendly modding ecosystem:

- **Isolated Scripting Crate (`crates/scripting`):** Prevents script runtime changes from forcing full game engine recompilations.
- **Phase boundary:** `crates/scripting` does not exist yet. The Papyrus host and Luau runtime remain inside `engine`. The script runtime decision (Taylor, 2026-12-02) is a pure-Rust port of the Papyrus VM, and ADR-0016 (accepted in part; phase 3 crates `script-api` and `scripting` accepted on 2026-12-04) creates `scripting` as a new crate for it. The Lua items in this section describe the existing code, not the target.
- **Type Definitions (`.d.lua` / EmmyLua / LuaLS):** Generates static type definitions for IDEs (VS Code, Zed, Neovim, Cursor), providing instant autocompletion, inline API docs, and static type checking.
- **Luarocks Package Distribution:** Enables distribution of type defs and community mod libraries via standard Lua package management tools.

---

## 4. Technology Stack & Tools

- **Language:** Rust (2024 Edition)
- **Engine Framework:** [Bevy](https://bevyengine.org/) (v0.19+)
- **Graphics Backend:** `wgpu` (Vulkan / Metal / DirectX 12 / WebGPU)
- **Scripting Engine:** Luau via the `mlua` crate with the `luau-jit` feature. It runs in the Papyrus host inside `engine` today. The decided target is a pure-Rust Papyrus VM in a new `scripting` crate (ADR-0016; phase 3 crates accepted on 2026-12-04).
- **Modder Tooling:** EmmyLua / LuaLS `.d.lua` type definitions + Luarocks package manager
- **3D Exporter:** `mesh_tools` (`GltfBuilder`)
- **Texture Encoder:** `basis-universal` + `ddsfile`
- **Database & Cache:** SQLite 3 (`rusqlite` + `rtree`) + `rkyv` zero-copy memory mapping
- **UI Engine:** Bevy 0.19 `bsn!` (Bevy Scene Notation) declarative macro trees
