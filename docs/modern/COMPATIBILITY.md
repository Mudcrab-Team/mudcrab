# Compatibility

## Initial input profile

The supplied Steam install is Skyrim SE/AE executable `1.7.104.0`, Steam build `24914197`. The [upstream corpus tool](../../tools/schema_validation/README.md#corpus-inventory) matched the executable's exact SHA-256 and hashed all 80 plugins and 93 archives. All declared masters and all 75 catalog entries were present. Every Creation had a same-stem archive. TES4 headers include 1.70 and 1.71, and archive headers are BSA v105. [Steam build record](https://steamdb.info/patchnotes/24914197/)

- The Proton `Plugins.txt` has no explicit entries. The five implicit masters followed by the 75 names in `Skyrim.ccc` account for all installed plugins. The corpus tool validated that every declared master precedes its dependent in that candidate order. Runtime activation remains unobserved.
- The Proton INI selects English. Metadata-only inspection of the 93 archive indexes found 181,654 entries and 2,160 bundled string banks, including 240 English banks. The scan verified index and stored-entry bounds. Localisation playback and string lookup remain untested.
- The INI names 18 base archive entries. Seventeen are present. `Skyrim - Patch.bsa` is a legacy entry in the shipped default INI and its absence is expected on Steam build `24914197`. Indexes for the installed configured archives contain 44 repeated paths. Verify final archive precedence with the converter or runtime. [Steam disk depot](https://steamdb.info/depot/489831/) · [Steam core depot](https://steamdb.info/depot/489832/) · [DynDOLOD SE/AE notes](https://dyndolod.info/Mods/Skyrim-Special-Edition-Skyrim-Anniversary-Edition)
- The corpus manifest remains an incomplete candidate. Active-state semantics, content provenance and an accepted comparison pin set still need evidence. Raw manifests, archive observations and the fixture index are stored locally under ignored `.mudcrab-local/m1/`.

| Format or interface | Read | Conversion | Runtime | Diagnostic evidence |
| --- | --- | --- | --- | --- |
| ESM, ESP, ESL | TES4 headers and masters observed locally. Typed record decoding and override rules exist. | Original world database export passed upstream CI. | World and door projections exist. Local launch pending. | Candidate master closure and order validated. Field coverage varies by record family. |
| BSA | Local v105 indexes observed. v104/v105 readers are in source. | Original extraction and archive repair passed upstream CI. | Converted assets load through the generated VFS and caches. Local precedence pending. | Archive hashes and metadata bounds checked. Repeated paths and the expected legacy INI entry recorded. |
| NIF | Model, material and collision readers are in source. | Original static GLB conversion passed upstream CI. | Skinned and static rendering paths exist. Local smoke pending. | Qualify unsupported model blocks, materials and collision shapes per input. |
| DDS | Desktop BC format and uncompressed texture readers are in source. | Original KTX2 conversion passed upstream CI. | Desktop texture paths exist. Local graphics acceptance pending. | Qualify warnings for unsupported texture formats, mip data and platform fallback. |
| HKX | Packfile and spline reading exist. | Supported idle and animation clip export is partial. | Authored movement/idle slice is in source. Behavior graphs and event coverage remain unqualified. | Retain unsupported skeleton, clip and graph reports before expanding coverage. |
| PEX | Bytecode parsing and verification are in source. | Original Luau transpilation passed upstream CI. | Bounded, opt-in host supports selected native calls and events. | Transpiler rejection and Papyrus parity tooling exist. Real script coverage remains open. |
| STRINGS, DLSTRINGS, ILSTRINGS | Bundled names and locales observed locally. | Localised record projection and language selection are in source. | Localised lookup remains unverified for this install. | Record missing banks, fallback and invalid ID handling. |
| NAVM and NAVI | Typed record decoding is in source. | Typed records can be retained. Navigation conversion remains unverified. | Navigation on these records is unverified. | Report unsupported topology or links when navigation integration lands. |
| LAND, CELL and WRLD | Typed landscape, cell and worldspace readers are in source. | Original exterior and interior export passed upstream CI. | Terrain, LOD and streaming paths exist. Local route pending. | Exercise missing textures, cell links and stale cache handling. |
| LIP, FUZ and XWM | LIP inspection code exists. FUZ and XWM read coverage is unqualified. | Voice and lip-sync conversion remain unqualified. | Voice and lip-sync acceptance pending. | Retain explicit unsupported-format and playback diagnostics. |
| SWF/GFX | Upstream UI planning references these formats. | Conversion unqualified. | Original native UI can be tested independently. | No compatibility verdict for legacy menus. |
| MO2 and Vortex | MO2 profile resolver is in source. Vortex import is unqualified. | MO2 can supply a virtual Data tree. | Converted pack and active profile require inspection. | Verify missing dependencies and archive-winner behavior. |
| Legacy saves and DLLs | Separate compatibility work. | Unqualified. | Bethesda-specific extensions are outside the current runtime baseline. | Report unsupported interfaces clearly. |

Legendary Edition needs a separate corpus. The v104 BSA reader is a starting point. Plugin semantics, older NIF and HKX variants, conversion, and runtime behavior each require their own fixtures.

[Converter guide](../guides/converter.md) · [Converter modules](../../crates/converter/src/lib.rs) · [Resource-pack and legacy ID paths](../../crates/converter/src/esm/load_order.rs)

Qualify Linux and Windows with original fixtures first. Use separate evidence for modern official data, mods and older Legendary Edition variants. Proprietary content stays in the user's source installation or private test inputs. Publish compatibility totals and version metadata without reproducing protected content.
