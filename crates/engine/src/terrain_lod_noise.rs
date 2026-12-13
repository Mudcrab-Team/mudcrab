use bevy::{
    asset::{LoadState, embedded_asset},
    ecs::system::SystemParam,
    image::{
        ImageAddressMode, ImageFilterMode, ImageLoaderSettings, ImageSampler,
        ImageSamplerDescriptor,
    },
    pbr::{ExtendedMaterial, MaterialExtension, MaterialPlugin},
    prelude::*,
    render::{render_resource::ShaderType, storage::ShaderBuffer},
    shader::{ShaderRef, load_shader_library},
};

use crate::{config::EngineConfig, visual_profile::VisualProfile};

pub(crate) type NoisyTerrainLodMaterial = ExtendedMaterial<StandardMaterial, LandNoise>;

#[derive(ShaderType, Reflect, Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct TerrainLodSettings {
    /// `x`: 1.0 when land noise is enabled, else 0.0.
    /// `y`: base local Z drop (`230.0`, retail `fLODLandDropAmount`).
    /// `z`: chunk tier width scale in cells (`4.0`, `8.0`, or `16.0`).
    pub flags: Vec4,
}

/// The lowering rectangle: `xy` is the loaded-grid rectangle centre in render-origin Creation XY,
/// and `zw` is the half extents minus 15.0, negative when nothing is lowered.
///
/// Every LOD land material binds this one buffer. The rectangle changes while near land fades in,
/// and a copy in each material would prepare every material again on each change.
#[derive(Resource, Clone)]
pub(crate) struct LodOverlapBuffer(pub Handle<ShaderBuffer>);

impl LodOverlapBuffer {
    pub const EMPTY_RECT: Vec4 = Vec4::new(0.0, 0.0, -1.0, -1.0);
}

/// Writes [`LodOverlapBuffer`]. A world without the renderer's buffer assets has nothing to write.
#[derive(SystemParam)]
pub(crate) struct LodOverlapUpload<'w> {
    handle: Option<Res<'w, LodOverlapBuffer>>,
    buffers: Option<ResMut<'w, Assets<ShaderBuffer>>>,
}

impl LodOverlapUpload<'_> {
    /// Puts `rect` in the buffer. Returns false when there is no buffer yet.
    pub fn write(&mut self, rect: Vec4) -> bool {
        let (Some(handle), Some(buffers)) = (&self.handle, self.buffers.as_deref_mut()) else {
            return false;
        };
        let Some(mut buffer) = buffers.get_mut(&handle.0) else {
            return false;
        };
        buffer.set_data(rect);
        true
    }
}

fn create_overlap_buffer(mut commands: Commands, mut buffers: ResMut<Assets<ShaderBuffer>>) {
    let buffer = ShaderBuffer::from(LodOverlapBuffer::EMPTY_RECT);
    commands.insert_resource(LodOverlapBuffer(buffers.add(buffer)));
}

#[derive(Asset, TypePath, Clone, Default, bevy::render::render_resource::AsBindGroup)]
pub(crate) struct LandNoise {
    #[texture(100)]
    #[sampler(101)]
    pub image: Option<Handle<Image>>,
    #[uniform(102)]
    pub settings: TerrainLodSettings,
    /// [`LodOverlapBuffer`].
    #[storage(103, read_only)]
    pub overlap: Handle<ShaderBuffer>,
}

impl MaterialExtension for LandNoise {
    fn vertex_shader() -> ShaderRef {
        "embedded://engine/shaders/terrain_lod_noise.wgsl".into()
    }

    fn fragment_shader() -> ShaderRef {
        "embedded://engine/shaders/terrain_lod_noise.wgsl".into()
    }

    fn prepass_vertex_shader() -> ShaderRef {
        "embedded://engine/shaders/terrain_lod_prepass.wgsl".into()
    }
}

#[derive(Resource)]
pub(crate) struct LandNoiseImage(Handle<Image>);

impl LandNoiseImage {
    pub(crate) fn loaded(&self, server: &AssetServer) -> Option<&Handle<Image>> {
        matches!(server.get_load_state(self.0.id()), Some(LoadState::Loaded)).then_some(&self.0)
    }

    fn loading(&self, server: &AssetServer) -> bool {
        matches!(
            server.get_load_state(self.0.id()),
            Some(LoadState::Loading | LoadState::NotLoaded)
        )
    }
}

#[derive(SystemParam)]
pub(crate) struct LandNoiseMaterials<'w> {
    image: Option<Res<'w, LandNoiseImage>>,
    pub overlap: Option<Res<'w, LodOverlapBuffer>>,
    pub materials: Option<ResMut<'w, Assets<NoisyTerrainLodMaterial>>>,
}

impl LandNoiseMaterials<'_> {
    pub fn loading(&self, server: &AssetServer) -> bool {
        self.image
            .as_ref()
            .is_some_and(|image| image.loading(server))
    }

    pub fn loaded(&self, server: &AssetServer) -> Option<Handle<Image>> {
        self.image.as_ref()?.loaded(server).cloned()
    }
}

pub(crate) struct TerrainBlendShaderPlugin;

impl Plugin for TerrainBlendShaderPlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "shaders/terrain_blend.wgsl");
        load_shader_library!(app, "shaders/terrain_normal.wgsl");
    }
}

pub(crate) struct TerrainLodNoisePlugin;

impl Plugin for TerrainLodNoisePlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<TerrainBlendShaderPlugin>() {
            app.add_plugins(TerrainBlendShaderPlugin);
        }
        embedded_asset!(app, "shaders/terrain_lod_noise.wgsl");
        embedded_asset!(app, "shaders/terrain_lod_prepass.wgsl");
        app.add_plugins(MaterialPlugin::<NoisyTerrainLodMaterial>::default())
            .add_systems(Startup, (load_land_noise, create_overlap_buffer))
            .add_systems(Update, report_land_noise_load_failure);
    }
}

fn load_land_noise(mut commands: Commands, config: Res<EngineConfig>, server: Res<AssetServer>) {
    if config.visual_profile != VisualProfile::Skyrim {
        return;
    }
    // Skyrim's shared terrain noise texture, with the pack's KTX2 extension (RF-S9-A1-4).
    // https://github.com/Mudcrab-Team/skyrim_decomp/pull/946, G02.
    let image = server
        .load_builder()
        .with_settings(|settings: &mut ImageLoaderSettings| {
            settings.is_srgb = false;
            // Wrap, linear filtering, point mip selection and maximum LOD 0 (RF-S9-A1-5):
            // https://github.com/Mudcrab-Team/skyrim_decomp/pull/946, G03.
            settings.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
                address_mode_u: ImageAddressMode::Repeat,
                address_mode_v: ImageAddressMode::Repeat,
                mag_filter: ImageFilterMode::Linear,
                min_filter: ImageFilterMode::Linear,
                mipmap_filter: ImageFilterMode::Nearest,
                lod_max_clamp: 0.0,
                ..default()
            });
        })
        .load("textures/terrain/noise.ktx2");
    commands.insert_resource(LandNoiseImage(image));
}

fn report_land_noise_load_failure(
    image: Option<Res<LandNoiseImage>>,
    server: Res<AssetServer>,
    mut reported: Local<bool>,
) {
    if *reported {
        return;
    }
    let Some(image) = image else {
        return;
    };
    // STAND-IN(#1222): LOD land without the noise image draws the plain block colour.
    if let Some(LoadState::Failed(error)) = server.get_load_state(image.0.id()) {
        error!("Terrain LOD land noise failed to load; using the base colour: {error}");
        *reported = true;
    }
}

#[cfg(test)]
mod tests {
    use wgpu::naga::{Expression, Literal, front::wgsl};

    // Evaluate the production functions with Naga. This tests the shader's coefficients
    // and arithmetic on machines without a graphics device.
    fn evaluate(name: &str, inputs: &str, component: &str) -> f64 {
        let shader = include_str!("shaders/terrain_blend.wgsl");
        let (_, function) = shader
            .split_once(&format!("fn {name}("))
            .expect("production shader function");
        let (_, body) = function.split_once('{').expect("function body");
        let (body, _) = body.split_once('}').expect("function end");
        let (equations, result) = body.split_once("return ").expect("function result");
        let equations = equations.replace("let ", "const ");
        let result = result.trim().trim_end_matches(';');
        let module = wgsl::parse_str(&format!(
            "{inputs} {equations} const result = ({result}){component};"
        ))
        .expect("constant evaluation of terrain blend");
        let (_, result) = module
            .constants
            .iter()
            .find(|(_, item)| item.name.as_deref() == Some("result"))
            .expect("result constant");
        match module.global_expressions[result.init] {
            Expression::Literal(Literal::F32(value)) => f64::from(value),
            ref other => panic!("expected a folded f32, got {other:?}"),
        }
    }

    #[test]
    fn terrain_blend_reaches_the_reviewed_ramp_endpoints() {
        for (distance, expected) in [
            (6963.19970703125, 0.0),
            (8294.3996, 0.5),
            (9625.599609375, 1.0),
        ] {
            let value = evaluate(
                "terrain_blend_ramp",
                &format!("const distance: f32 = {distance};"),
                "",
            );
            assert!((value - expected).abs() < 0.000002);
        }
    }

    #[test]
    fn terrain_blend_gate_disables_the_full_ramp() {
        for (gate, expected) in [(0, 0.0), (1, 0.75)] {
            let value = evaluate(
                "terrain_blend_weight",
                &format!("const ramp: f32 = 0.75; const gate: f32 = {gate}.0;"),
                "",
            );
            assert!((value - expected).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn terrain_atlas_uv_scales_and_adds_the_cell_offset_before_flipping_v() {
        let inputs = "
            const cell_uv = vec2<f32>(0.5, 0.25);
            const atlas = vec4<f32>(1.0 / 4.0, 2.0 / 4.0, 1.0 / 4.0, 1.0);
        ";
        for (component, expected) in [(".x", 0.375), (".y", 0.4375)] {
            let value = evaluate("terrain_atlas_uv", inputs, component);
            assert!((value - expected).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn both_near_mesh_paths_and_lod_use_the_same_noise_sample() {
        for shader in [
            include_str!("shaders/terrain_lod_noise.wgsl"),
            include_str!("shaders/terrain.wgsl"),
            include_str!("terrain_merge/terrain_merged.wgsl"),
        ] {
            assert!(shader.starts_with("#import engine::terrain_blend::"));
            assert!(shader.contains("noisy_land_colour("));
            assert!(!shader.contains("fn noise_multiplier"));
        }
    }

    /// SPEC-1 section 9.2: the distant blend's target 0 alpha is `Bd.a md s vc.a`, and 0 where
    /// the blend weight is 0.
    #[test]
    fn the_retail_land_alpha_follows_the_distant_blend() {
        for (s, expected) in [(0.0, 0.0), (0.5, 0.5 * 0.8 * 0.6 * 0.5)] {
            let value = evaluate(
                "retail_land_alpha",
                &format!(
                    "const distant_alpha: f32 = 0.5; const multiplier: f32 = 0.8; \
                     const s: f32 = {s:?}; const vertex_alpha: f32 = 0.6;"
                ),
                "",
            );
            assert!((value - expected).abs() < 0.000002, "{s}: {value}");
        }
    }

    #[test]
    fn land_noise_uses_red_and_reduces_its_strength_on_brighter_terrain() {
        for (base, red, expected) in [
            (0.0, 0.0, 0.37),
            (0.0, 1.0, 1.203333),
            (1.0, 0.0, 0.616667),
            (1.0, 1.0, 0.783333),
        ] {
            let value = evaluate(
                "noise_multiplier",
                &format!("const base = vec3<f32>({base}); const red: f32 = {red};"),
                "",
            );
            assert!((value - expected).abs() < 0.000002);
        }
    }

    /// RF-S9-A1-6: the block normal is `2 rgb - 1` in the tangent frame and keeps its length.
    #[test]
    fn lod_block_normal_decodes_the_block_texel_without_normalizing() {
        // East, up and north of the chunk frame in Bevy axes.
        let frame = "const tangent = vec3<f32>(1.0, 0.0, 0.0); \
                     const bitangent = vec3<f32>(0.0, 0.0, -1.0); \
                     const normal = vec3<f32>(0.0, 1.0, 0.0); \
                     const sample_rgb = vec3<f32>(0.75, 0.875, 0.9375);";
        // Red 0.75 is 0.5 east, green 0.875 is 0.75 north and blue 0.9375 is 0.875 up. The length
        // is above 1, so a normalized result would differ.
        for (component, expected) in [(".x", 0.5), (".y", 0.875), (".z", -0.75)] {
            let value = evaluate("lod_block_normal", frame, component);
            assert!((value - expected).abs() < 1e-6, "{component}: {value}");
        }
    }

    /// RF-S9-A1-5 and RF-S9-A1-6: under the retail path the LOD land shader reads the block
    /// diffuse and normal at level 0 and replaces Bevy's normalized normal.
    #[test]
    fn lod_land_reads_both_block_maps_at_level_zero() {
        let shader = include_str!("shaders/terrain_lod_noise.wgsl");
        for slot in ["base_color", "normal_map"] {
            let call = format!("pbr_bindings::{slot}_texture, pbr_bindings::{slot}_sampler, ");
            let (_, rest) = shader.split_once(&call).expect("block map read");
            let arguments = rest.split_once(')').expect("call end").0;
            assert!(arguments.ends_with(", 0.0"), "{slot}: {arguments}");
        }
        assert!(shader.contains("input.N = lod_block_normal("));
    }

    #[test]
    fn lod_land_drop_lowers_only_strictly_inside_overlap_rect() {
        // Rect covering [-10240, 10240]^2 minus 15 => centre (0, 0), half extent 10225.
        let rect = "const overlap_rect = vec4<f32>(0.0, 0.0, 10225.0, 10225.0);";
        // Static retail finding (unverified in-game): drops `(230 + transformedZ / 1e9)` before
        // multiplying by chunk width (4, 8, 16, 32).
        for width in [4.0f32, 8.0, 16.0, 32.0] {
            let drop_amount = crate::config::LOD_LAND_DROP_AMOUNT;
            let expected = width * (drop_amount + 1e-6);
            let inside = evaluate(
                "lod_land_drop",
                &format!(
                    "{rect} const drop_amount: f32 = {drop_amount:.1}; \
                     const width_scale: f32 = {width:.1}; \
                     const creation_xy = vec2<f32>(5000.0, -5000.0); const transformed_z: f32 = 1000.0;"
                ),
                "",
            );
            assert!(
                (inside - f64::from(expected)).abs() < 1e-3,
                "width={width} inside={inside} expected={expected}"
            );
            // On the cell boundary (10240 >= 10225): un-lowered so the skirt edge meets near land.
            let boundary = evaluate(
                "lod_land_drop",
                &format!(
                    "{rect} const drop_amount: f32 = {drop_amount:.1}; \
                     const width_scale: f32 = {width:.1}; \
                     const creation_xy = vec2<f32>(10240.0, 0.0); const transformed_z: f32 = 1000.0;"
                ),
                "",
            );
            assert_eq!(boundary, 0.0, "width={width} boundary={boundary}");
        }
        // Empty rect (-1, -1): nothing lowers.
        let empty = evaluate(
            "lod_land_drop",
            "const overlap_rect = vec4<f32>(0.0, 0.0, -1.0, -1.0); const drop_amount: f32 = 230.0; const width_scale: f32 = 4.0; const creation_xy = vec2<f32>(0.0, 0.0); const transformed_z: f32 = 1000.0;",
            "",
        );
        assert_eq!(empty, 0.0);
    }

    fn engine_shaders(directory: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(directory).expect("engine source directory") {
            let path = entry.expect("engine source entry").path();
            if path.is_dir() {
                engine_shaders(&path, found);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "wgsl")
            {
                found.push(path);
            }
        }
    }

    /// Retail applies the near-terrain lowering to LOD land only, and the distant clip bias to LOD
    /// land and to every water vertex shader (SPEC-9 rows RF-S9-A2-4 and RF-S9-A2-6, unreviewed
    /// transfer). Object LOD and tree LOD get neither, so where land and object LOD overlap, the
    /// bias on the land puts the object in front (static, two independent reads; unverified in
    /// game). A new shader that needs either one must change these lists.
    #[test]
    fn only_land_and_water_shaders_bias_and_only_lod_land_lowers() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut shaders = Vec::new();
        engine_shaders(&source, &mut shaders);
        // The definition, then the LOD land main pass and prepass.
        let land = [
            "terrain_blend.wgsl",
            "terrain_lod_noise.wgsl",
            "terrain_lod_prepass.wgsl",
        ];
        let land_and_water = [
            "terrain_blend.wgsl",
            "terrain_lod_noise.wgsl",
            "terrain_lod_prepass.wgsl",
            "water.wgsl",
        ];
        for (function, expected) in [
            ("lod_clip_z_bias", &land_and_water[..]),
            ("lod_land_drop", &land[..]),
        ] {
            let mut users: Vec<String> = shaders
                .iter()
                .filter(|path| {
                    std::fs::read_to_string(path)
                        .expect("engine shader")
                        .contains(function)
                })
                .map(|path| {
                    let name = path.file_name().expect("shader file name");
                    name.to_string_lossy().into_owned()
                })
                .collect();
            users.sort();
            assert_eq!(users, expected, "{function}");
        }
        // The water vertex shader writes the biased depth and leaves the world position alone.
        let water = include_str!("shaders/water.wgsl");
        assert!(water.contains("clip.z = lod_clip_z_bias(clip.z, clip.w);"));
        assert!(!water.contains("out.world_position.y -="));
        // Object LOD projects its unmodified world position.
        let object = include_str!("streaming/lod_object.wgsl");
        assert!(object.contains("out.position = position_world_to_clip(out.world_position.xyz);"));
        assert!(!object.contains("out.position.z"));
        assert!(!object.contains("out.world_position.y -="));
    }

    #[test]
    fn lod_clip_z_bias_applies_beyond_70000_in_reverse_z() {
        let near = evaluate(
            "lod_clip_z_bias",
            "const clip_z: f32 = 15.0; const clip_w: f32 = 50000.0;",
            "",
        );
        assert_eq!(near, 15.0);
        let far = evaluate(
            "lod_clip_z_bias",
            "const clip_z: f32 = 15.0; const clip_w: f32 = 81000.0;",
            "",
        );
        assert_eq!(far, 14.5);
        let ortho = evaluate(
            "lod_clip_z_bias",
            "const clip_z: f32 = 0.5; const clip_w: f32 = 1.0;",
            "",
        );
        assert_eq!(ortho, 0.5);
    }

    /// Retail adds `0.5 * saturate((clipZ - 70000) * 0.0001)` to the clip Z of a forward-Z
    /// projection, `clipZ = f / (f - n) * (d - n)` (static reading; unverified in game). Mudcrab's
    /// shader takes the view depth `d` (`clip.w`) for `clipZ`, so its ramp starts about 12 units
    /// early. This compares the view depth that each form moves a vertex to, on the ramp and past
    /// it.
    #[test]
    fn lod_clip_z_bias_follows_the_retail_forward_clip_z_on_the_ramp() {
        let near_plane = f64::from(crate::config::RETAIL_NEAR_DISTANCE);
        let far_plane = 353_840.0_f64;
        let scale = far_plane / (far_plane - near_plane);
        // View depth units. The approximation is largest on the ramp, about 3 units.
        let tolerance = 4.0;
        for (depth, shader_bias) in [(72_000.0, 0.1), (75_000.0, 0.25), (81_000.0, 0.5)] {
            // Bevy's infinite reverse-Z projection has `clip.z = near` and `clip.w = depth`.
            let biased = evaluate(
                "lod_clip_z_bias",
                &format!("const clip_z: f32 = {near_plane:?}; const clip_w: f32 = {depth:?};"),
                "",
            );
            assert!(
                (near_plane - biased - shader_bias).abs() < 1e-5,
                "{depth}: {biased}"
            );
            let shader_depth = near_plane * depth / biased;

            let clip_z = scale * (depth - near_plane);
            let retail_bias = 0.5 * ((clip_z - 70_000.0) * 0.0001).clamp(0.0, 1.0);
            // Forward-Z depth buffer value, then back to a view depth.
            let ndc = (clip_z + retail_bias) / depth;
            let retail_depth = near_plane / (1.0 - ndc / scale);

            assert!(
                retail_depth > depth,
                "{depth}: retail moves the vertex away"
            );
            assert!(
                (shader_depth - retail_depth).abs() < tolerance,
                "{depth}: shader {shader_depth}, retail {retail_depth}"
            );
        }
    }
}
