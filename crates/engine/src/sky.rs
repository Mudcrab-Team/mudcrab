//! A gradient sky dome drawn around the world camera.
//!
//! Skyrim draws its daytime sky as one dome (`meshes/sky/atmosphere.nif`) whose vertex colours are
//! weights rather than colours: red selects the weather's Horizon colour, green its Sky-Lower
//! colour and blue its Sky-Upper colour, and the vertex alpha fades the lowest 2.1 degrees out so
//! the fog colour behind the dome shows through at the horizon. The converted dome carries no
//! vertex colours, so the engine builds an equivalent dome here from the measured weight table.
//!
//! The dome follows the camera's position (not its rotation) and its vertex shader pins every
//! fragment to the far plane, so it never hides geometry however far that geometry is. It is
//! alpha-blended with no depth write, which also keeps it out of the depth prepass. The camera's
//! clear colour is the weather's Fog Far colour, which fills the dome's transparent band.
//!
//! The distance fog every world camera carries is the weather's power ramp over its fog near and far
//! distances, from the Fog Near to the Fog Far colour, so terrain fades into the band the dome leaves
//! open at the horizon. The palette, the distances and their blend by time of day come from the weather
//! record (`weather_sky.rs`).

use crate::world::database::CellKey;
use bevy::{
    asset::{RenderAssetUsages, embedded_asset},
    camera::visibility::{NoFrustumCulling, VisibilitySystems},
    ecs::{schedule::ScheduleConfigs, system::ScheduleSystem},
    light::NotShadowCaster,
    mesh::{Indices, MeshVertexBufferLayoutRef, PrimitiveTopology},
    pbr::{
        DirectionalAmbientCube, DistanceFog, FogFalloff, Material, MaterialPipeline,
        MaterialPipelineKey, MaterialPlugin,
    },
    prelude::*,
    render::render_resource::{
        AsBindGroup, RenderPipelineDescriptor, ShaderType, SpecializedMeshPipelineError,
    },
    shader::ShaderRef,
    transform::TransformSystems,
};

const SKY_SHADER: &str = "embedded://engine/shaders/sky.wgsl";

/// Radius of the dome mesh in world units. The vertex shader places the dome on the far plane,
/// so the radius does not decide what the dome covers for the camera it follows; it only needs
/// to be large enough that other cameras near that one (a mirrored water-reflection camera) are
/// still inside it.
pub const DOME_RADIUS: f32 = 32_768.0;
const DOME_SEGMENTS: u32 = 48;
const DOME_RINGS: u32 = 24;

/// Sort offset that places the dome behind every other transparent draw. The dome is centred on
/// the camera, so without it the dome would sort as the nearest transparent object and be drawn
/// over blended geometry that has only sky behind it.
const DOME_SORT_BIAS: f32 = -1.0e9;

/// One ring of the vanilla sky dome: the elevation seen from the dome centre and the weights of
/// the weather's Horizon, Sky-Lower and Sky-Upper colours there, plus the dome's opacity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomeMaskRow {
    pub elevation_degrees: f32,
    pub horizon: f32,
    pub lower: f32,
    pub upper: f32,
    pub alpha: f32,
}

const fn mask_row(
    elevation_degrees: f32,
    horizon: f32,
    lower: f32,
    upper: f32,
    alpha: f32,
) -> DomeMaskRow {
    DomeMaskRow {
        elevation_degrees,
        horizon,
        lower,
        upper,
        alpha,
    }
}

/// The vertex colours of `meshes/sky/atmosphere.nif` (shape `AtmosphereDome:0`, 24 vertices a
/// ring, no variation inside a ring), read ring by ring: red = Horizon, green = Sky-Lower,
/// blue = Sky-Upper, alpha = opacity. Between rows the dome interpolates linearly, as the
/// rasteriser does across the original triangles.
pub const DOME_MASKS: [DomeMaskRow; 16] = [
    mask_row(0.0, 1.0, 0.0, 0.0, 0.0),
    mask_row(0.5, 1.0, 0.0, 0.0, 0.22),
    mask_row(1.5, 1.0, 0.0, 0.0, 0.80),
    mask_row(2.1, 1.0, 0.0, 0.0, 1.0),
    mask_row(3.6, 0.933, 0.071, 0.0, 1.0),
    mask_row(5.6, 0.804, 0.220, 0.0, 1.0),
    mask_row(9.7, 0.490, 0.573, 0.0, 1.0),
    mask_row(14.5, 0.157, 0.910, 0.0, 1.0),
    mask_row(18.0, 0.020, 1.0, 0.016, 1.0),
    mask_row(19.4, 0.008, 1.0, 0.020, 1.0),
    mask_row(26.8, 0.0, 0.769, 0.306, 1.0),
    mask_row(34.9, 0.0, 0.471, 0.584, 1.0),
    mask_row(47.0, 0.0, 0.184, 0.831, 1.0),
    mask_row(59.1, 0.0, 0.063, 0.941, 1.0),
    mask_row(73.9, 0.0, 0.012, 0.984, 1.0),
    mask_row(90.0, 0.0, 0.0, 1.0, 1.0),
];

// The shader packs the row elevations four to a vector.
const _: () = assert!(DOME_MASKS.len() == 16);

/// The dome weights at an elevation in degrees, interpolated linearly between the measured rows
/// and held at the first and last row outside them.
pub fn dome_mask(elevation_degrees: f32) -> DomeMaskRow {
    let first = DOME_MASKS[0];
    let last = DOME_MASKS[DOME_MASKS.len() - 1];
    if elevation_degrees.is_nan() || elevation_degrees <= first.elevation_degrees {
        return first;
    }
    if elevation_degrees >= last.elevation_degrees {
        return last;
    }
    for pair in DOME_MASKS.windows(2) {
        let (below, above) = (pair[0], pair[1]);
        if elevation_degrees <= above.elevation_degrees {
            let t = (elevation_degrees - below.elevation_degrees)
                / (above.elevation_degrees - below.elevation_degrees);
            // Exact at both rows.
            let lerp = |a: f32, b: f32| a * (1.0 - t) + b * t;
            return DomeMaskRow {
                elevation_degrees,
                horizon: lerp(below.horizon, above.horizon),
                lower: lerp(below.lower, above.lower),
                upper: lerp(below.upper, above.upper),
                alpha: lerp(below.alpha, above.alpha),
            };
        }
    }
    last
}

/// What one weather lights the world with at one time of day: the sun's colour and the six-axis
/// ambient cube of the weather's `DALC` record.
///
/// Weather colours are 8-bit sRGB values. Bevy has one ambient colour per view rather than an
/// ambient cube, so [`WeatherLighting::mean_ambient`] folds the cube to its linear mean.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct WeatherLighting {
    /// `NAM0`'s Sunlight colour.
    pub sunlight: Color,
    /// `DALC`'s six faces in stored order: +X, -X, +Y, -Y, +Z, -Z (the converter schema's
    /// `positive_x` ... `negative_z`).
    ///
    /// The labels name the stored slot, not the direction a face lights. The recovered ambient
    /// arithmetic (`docs/research/skyrim-environment-preparation-20261009.md`, "Six-face ambient
    /// matrix") is `ambient(N) = (Xminus - Xplus)/2 * N.x + (Yminus - Yplus)/2 * N.y +
    /// (Zminus - Zplus)/2 * N.z + mean`, so a stored positive face lights the opposite normal: the
    /// bright sixth face, "Z-", is what an upward normal reads. The record agrees - at sunset the
    /// sixth carries the sunset tint (146,132,131) while the fifth stays a neutral grey (80,83,90).
    pub ambient_cube: [Color; 6],
}

impl WeatherLighting {
    /// `SkyrimClear` (`WTHR` 0x0000081A, as left by Update.esm), day column: `NAM0` Sunlight
    /// 190,181,171 and `DALC` row 2 of 4 (sunrise, day, sunset, night).
    pub const SKYRIM_CLEAR_DAY: Self = Self {
        sunlight: Color::srgb_u8(190, 181, 171),
        ambient_cube: [
            Color::srgb_u8(108, 146, 164),
            Color::srgb_u8(94, 134, 142),
            Color::srgb_u8(101, 145, 154),
            Color::srgb_u8(100, 135, 155),
            Color::srgb_u8(77, 129, 136),
            Color::srgb_u8(191, 214, 221),
        ],
    };

    /// The ambient a surface with this normal reads, in linear light, with the normal in engine
    /// coordinates (`Creation(x, y, z) -> engine(x, z, -y)`).
    ///
    /// This is the recovered affine form with the unresolved global term `G` taken as zero; see
    /// [`WeatherLighting::ambient_cube`]. The native arithmetic runs on 8-bit values without an
    /// sRGB decode; the faces are decoded here because the engine composes in linear light.
    pub fn ambient_toward(&self, normal: Vec3) -> LinearRgba {
        let [x_plus, x_minus, y_plus, y_minus, z_plus, z_minus] =
            self.ambient_cube.map(|face| face.to_linear());
        let mean = (x_plus + x_minus + y_plus + y_minus + z_plus + z_minus) * (1.0 / 6.0);
        let dx = (x_minus - x_plus) * 0.5;
        let dy = (y_minus - y_plus) * 0.5;
        let dz = (z_minus - z_plus) * 0.5;
        // Creation (x, y, z) is engine (x, z, -y): the engine's up axis reads Creation's Z.
        mean + dx * normal.x + dz * normal.y - dy * normal.z
    }

    /// The ambient colour Bevy's single ambient takes: what a normal-less surface reads, which is
    /// the mean of the six faces. Bevy has one ambient colour per view, not a cube.
    pub fn mean_ambient(&self) -> Color {
        Color::LinearRgba(self.ambient_toward(Vec3::ZERO))
    }

    /// The sun colour and flat ambient colour a `skyrim` scene holds before a weather or a cell
    /// writes them: the raw bytes of the sun and the mean of the `DALC` faces, with no sRGB
    /// decode. `app::setup_world` spawns them from [`Self::default`]. When an active weather lacks
    /// a lighting value under `skyrim`, [`drive_exterior_lighting`] writes this fixed day light for
    /// near objects (`STAND-IN(#1007): fixed day light replaces an incomplete weather record`)
    /// instead of keeping the previous weather's colours, matching `DistantTree` LOD, and warns
    /// once per weather and missing row.
    pub fn retail_flat_colours(&self) -> (Color, Color) {
        let mean = self.directional_ambient().mean;
        (
            crate::retail_lighting::raw_colour(self.sunlight),
            Color::linear_rgb(mean.x, mean.y, mean.z),
        )
    }

    /// The whole cube as the render resource the `skyrim` profile's ambient term reads (#1010,
    /// #653 open point 4): the mean and the three half differences in Creation axes, from the
    /// raw colour bytes divided by 255, with no sRGB decode. Retail's Lighting shader adds the
    /// record colours without a decode, the `skyrim` profile samples textures raw, and the object
    /// LOD material takes the same raw rows (`lod_object_material.rs`). Face order and axes are
    /// the object LOD path's too: slope X is `(face 1 - face 0) / 2`, Y is `(face 3 - face 2) / 2`
    /// and Z is `(face 5 - face 4) / 2`, applied to `(n.x, -n.z, n.y)` of the engine normal. NEEDS 41
    /// (reviewed) gives the same face order and axes. The record's type names (`x_pos` and so on in
    /// the converter schema, `max` and `min` in the type) are labels: this code uses the file order
    /// F0 to F5 and the slope formula only.
    ///
    /// The cube's mean is therefore not [`Self::mean_ambient`], which decodes sRGB for the flat
    /// ambient of the `mudcrab` profile. The result is enabled. Use
    /// [`DirectionalAmbientCube::default`] to switch the term off.
    pub fn directional_ambient(&self) -> DirectionalAmbientCube {
        // F0 to F5 in file order. Their record names are labels: the first of each pair is the
        // negative-side colour (NEEDS 41, reviewed), so the slopes follow the formula.
        let [f0, f1, f2, f3, f4, f5] = self.ambient_cube.map(|face| {
            let raw = face.to_srgba();
            Vec3::new(raw.red, raw.green, raw.blue)
        });
        DirectionalAmbientCube {
            enabled: true,
            mean: (f0 + f1 + f2 + f3 + f4 + f5) * (1.0 / 6.0),
            slope_x: (f1 - f0) * 0.5,
            slope_y: (f3 - f2) * 0.5,
            slope_z: (f5 - f4) * 0.5,
        }
    }
}

impl Default for WeatherLighting {
    fn default() -> Self {
        Self::SKYRIM_CLEAR_DAY
    }
}

/// The colours one weather gives the sky at one time of day.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct SkyPalette {
    pub upper: Color,
    pub lower: Color,
    pub horizon: Color,
    /// `NAM0`'s Fog Near colour: the colour vanilla's fog starts from at the camera.
    pub fog_near: Color,
    pub fog_far: Color,
    /// The weather's fog distances. `None` when the record omitted a fog field: no fog is drawn.
    pub fog_ramp: Option<FogRamp>,
    /// Mudcrab uses this to scale the look: the fog distances are divided by it, so a larger value is a denser fog.
    /// A weather record's own palette always has 1.0; only the `cool-gray` look changes it.
    pub fog_density_scale: f32,
    /// Linear scale on the dome and clear colour, for calibrating the sky against lit surfaces.
    pub brightness: f32,
}

impl SkyPalette {
    /// `SkyrimClear` (`WTHR` 0x0000081A): the day column of its `NAM0` Water Multiplier colour, which
    /// the retail water shader multiplies into the shallow, deep and reflection colours
    /// (`evidence/rea-20261114/s1-water-mix.md`, RF-SHADER-007: the Sky `+0x150` colour, written once
    /// per frame). Read from the `weather_colors` table of the registered packs. The engine's sky is
    /// this static day palette, so this is the matching value; a weather and time-of-day driven
    /// multiplier is not implemented.
    pub const SKYRIM_CLEAR_DAY_WATER_MULTIPLIER: [u8; 3] = [175, 237, 214];

    /// `SkyrimClear` (`WTHR` 0x0000081A, as left by Update.esm): the day column of its `NAM0`
    /// Sky-Upper, Sky-Lower, Horizon and Fog colours and of its `FNAM` fog distances. Weather
    /// colours are 8-bit sRGB values. A world database run reads the record instead
    /// (`weather_sky.rs`); this constant serves the fixtures that have no database.
    pub const SKYRIM_CLEAR_DAY: Self = Self {
        upper: Color::srgb_u8(21, 77, 117),
        lower: Color::srgb_u8(60, 135, 183),
        horizon: Color::srgb_u8(125, 163, 183),
        fog_near: Color::srgb_u8(35, 98, 124),
        fog_far: Color::srgb_u8(116, 168, 203),
        // The day column of the record's `FNAM`: near 0, far 80,000, power 0.4, max 0.85.
        fog_ramp: Some(FogRamp {
            near: 0.0,
            far: 80_000.0,
            power: 0.4,
            max: 0.85,
        }),
        fog_density_scale: 1.0,
        brightness: 1.0,
    };

    /// The dome colour at an elevation: `R * Horizon + G * Sky-Lower + B * Sky-Upper` over the
    /// sRGB-encoded colours, as vanilla mixes them, with the dome's alpha.
    pub fn dome_colour(&self, elevation_degrees: f32) -> Srgba {
        let mask = dome_mask(elevation_degrees);
        mix_row(self, mask)
    }

    /// The Fog Near colour with the same brightness scale as the clear colour, linear.
    pub fn fog_near_colour(&self) -> Color {
        self.scaled(self.fog_near.to_linear())
    }

    /// The Fog Near and Fog Far colours a fog look draws, with the brightness scale: decoded from
    /// sRGB under [`FogLook::Mudcrab`], and the record's bytes / 255 under [`FogLook::Retail`]
    /// (SPEC-1 section 2.1).
    fn fog_colours(&self, look: FogLook) -> (Color, Color) {
        let linear = |colour: Color| match look {
            FogLook::Mudcrab => colour.to_linear(),
            FogLook::Retail => crate::retail_lighting::raw_colour(colour).to_linear(),
        };
        (
            self.scaled(linear(self.fog_near)),
            self.scaled(linear(self.fog_far)),
        )
    }

    fn scaled(&self, colour: LinearRgba) -> Color {
        Color::LinearRgba(LinearRgba::rgb(
            colour.red * self.brightness,
            colour.green * self.brightness,
            colour.blue * self.brightness,
        ))
    }

    /// The colour the camera clears to: Fog Far outside, black inside an interior cell.
    pub fn clear_colour(&self, space: CameraSpace) -> Color {
        match space {
            CameraSpace::Exterior => self.scaled(self.fog_far.to_linear()),
            CameraSpace::Interior => Color::BLACK,
        }
    }
}

impl Default for SkyPalette {
    fn default() -> Self {
        Self::SKYRIM_CLEAR_DAY
    }
}

fn mix_row(palette: &SkyPalette, mask: DomeMaskRow) -> Srgba {
    let horizon = palette.horizon.to_srgba();
    let lower = palette.lower.to_srgba();
    let upper = palette.upper.to_srgba();
    let mix = |h: f32, l: f32, u: f32| mask.horizon * h + mask.lower * l + mask.upper * u;
    Srgba::new(
        mix(horizon.red, lower.red, upper.red),
        mix(horizon.green, lower.green, upper.green),
        mix(horizon.blue, lower.blue, upper.blue),
        mask.alpha,
    )
}

/// Whether the camera stands in an exterior or an interior cell. The dome is drawn only outside.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CameraSpace {
    #[default]
    Exterior,
    Interior,
}

impl CameraSpace {
    pub fn of(cell: CellKey) -> Self {
        match cell {
            CellKey::Exterior { .. } => Self::Exterior,
            CellKey::Interior(_) => Self::Interior,
        }
    }
}

/// A weather's fog distances as the record states them (`FNAM`), in world units, blended by part
/// of the day (`weather_sky.rs`). `near` and `far` bound the ramp, `power` is its exponent and
/// `max` caps the fog amount.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FogRamp {
    pub near: f32,
    pub far: f32,
    pub power: f32,
    pub max: f32,
}

/// Warm tint for the sun's glow inside the fog, from Bevy's atmospheric fog example. Its alpha
/// is the glow strength. Mudcrab uses it for its own look; whether retail draws a sun glow in its
/// fog is unverified. The `skyrim` profile does not use it (`FogLook::Retail`).
pub const FOG_DIRECTIONAL_LIGHT_COLOR: Color = Color::srgba(1.0, 0.95, 0.85, 0.5);

/// Concentration of the sun's glow inside the fog, from Bevy's atmospheric fog example.
/// Mudcrab uses it with [`FOG_DIRECTIONAL_LIGHT_COLOR`].
pub const FOG_DIRECTIONAL_LIGHT_EXPONENT: f32 = 30.0;

/// Which fog look the exterior camera gets. The ramp is the weather's in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FogLook {
    /// The `mudcrab` profile: the weather's ramp plus a warm sun glow inside the fog
    /// (Mudcrab uses Bevy's example glow for its own look).
    #[default]
    Mudcrab,
    /// The `skyrim` profile: the weather's ramp and nothing else.
    Retail,
}

impl FogLook {
    pub fn of(profile: crate::visual_profile::VisualProfile) -> Self {
        match profile {
            crate::visual_profile::VisualProfile::Mudcrab => Self::Mudcrab,
            crate::visual_profile::VisualProfile::Skyrim => Self::Retail,
        }
    }
}

/// The exterior distance fog for one palette, from the weather's fog distances, power and max, in
/// the Fog Near and Fog Far colours. `None` when the palette has no ramp (the weather record
/// omitted a fog field), or the ramp draws nothing (`far <= near`, `max <= 0` or a power that is
/// not positive and finite): no fog is drawn and nothing is invented in its place.
///
/// The formula is retail's (verified, `skyrim_decomp#812`, a static reading of 1.7.104.0), with
/// `s = saturate((d - near) / (far - near))`, `F = min(s^power, max)` and the fog colour
/// `near colour + F * (far colour - near colour)`. A fragment then runs from its lit colour to the
/// fog colour by `F`. The drawing is the vendored `FogFalloff::PowerRamp` of `vendor/bevy_pbr`.
///
/// What differs from retail, all UNVERIFIED as to its effect on the picture:
/// - Retail's `d` is the length of the clip-space XYZ before the divide by W, so it depends on the
///   projection. Mudcrab uses the world distance from the camera, because that is what Bevy's fog
///   has.
/// - Retail evaluates the fog at the vertices and interpolates it. Bevy evaluates it per pixel.
/// - Retail's lit colour then goes through further steps whose runtime flags are not known. They
///   are not drawn.
pub fn fog_for(palette: &SkyPalette) -> Option<DistanceFog> {
    exterior_fog(palette, 1.0, FogLook::Mudcrab)
}

/// The weather's fog fields for one frame, scaled by the density scales, in the fog colours. The
/// density scales divide the distances, so a larger scale draws a denser fog; the floor keeps a
/// zero multiplier finite. `None` when the palette has no ramp (the record omitted a fog field).
/// The result may still be a ramp that draws nothing; see `RetailFogParams::is_drawn`.
///
/// The far colour is the clear colour - the Fog Far colour the dome's transparent band lets
/// through - so fogged terrain runs into the band without a seam.
fn exterior_params(
    palette: &SkyPalette,
    user_multiplier: f32,
    look: FogLook,
) -> Option<crate::retail_fog::RetailFogParams> {
    let ramp = palette.fog_ramp?;
    let scale = (palette.fog_density_scale * user_multiplier).max(1.0e-3);
    let linear = |colour: Color| {
        let linear = colour.to_linear();
        [linear.red, linear.green, linear.blue]
    };
    let (near_colour, far_colour) = palette.fog_colours(look);
    let params = crate::retail_fog::RetailFogParams {
        near: ramp.near / scale,
        far: ramp.far / scale,
        power: ramp.power,
        max: ramp.max.clamp(0.0, 1.0),
        near_rgb: linear(near_colour),
        far_rgb: linear(far_colour),
    };
    Some(params)
}

/// [`fog_for`] with the player's fog-density multiplier and the look.
///
/// Under [`FogLook::Retail`] the falloff is `FogFalloff::PowerRampBlended`: the same ramp, which
/// Bevy's shaders apply only to draws that are not in the opaque pass (water, effects and other
/// blended draws). The opaque scene takes its fog from the full-screen pass of [`retail_fog_pass`].
fn exterior_fog(palette: &SkyPalette, user_multiplier: f32, look: FogLook) -> Option<DistanceFog> {
    let params =
        exterior_params(palette, user_multiplier, look).filter(|params| params.is_drawn())?;
    // The cap is the colour's alpha.
    let (glow, exponent) = match look {
        FogLook::Mudcrab => (FOG_DIRECTIONAL_LIGHT_COLOR, FOG_DIRECTIONAL_LIGHT_EXPONENT),
        FogLook::Retail => (
            Color::NONE,
            DistanceFog::default().directional_light_exponent,
        ),
    };
    Some(distance_fog(&params, look, glow, exponent))
}

/// The camera fog of one drawn ramp.
fn distance_fog(
    params: &crate::retail_fog::RetailFogParams,
    look: FogLook,
    glow: Color,
    exponent: f32,
) -> DistanceFog {
    let (start, end, power) = (params.near, params.far, params.power);
    let colour = |[r, g, b]: [f32; 3]| Color::linear_rgb(r, g, b);
    let near_color = colour(params.near_rgb);
    DistanceFog {
        // The cap is the colour's alpha.
        color: colour(params.far_rgb).with_alpha(params.max),
        directional_light_color: glow,
        directional_light_exponent: exponent,
        falloff: match look {
            FogLook::Mudcrab => FogFalloff::PowerRamp {
                start,
                end,
                power,
                near_color,
            },
            FogLook::Retail => FogFalloff::PowerRampBlended {
                start,
                end,
                power,
                near_color,
            },
        },
    }
}

/// The retail composite for one palette (`retail_fog.rs`), from the same weather fog fields as
/// [`exterior_fog`]. `None` for [`FogLook::Mudcrab`], which fogs in its materials. Retail always
/// composites: a palette with no ramp (the record omitted a fog field) takes the no-fog record,
/// which clips and applies no `k`, and nothing is invented.
fn retail_fog_pass(
    palette: &SkyPalette,
    user_multiplier: f32,
    look: FogLook,
) -> Option<crate::retail_fog::RetailFogPass> {
    use crate::retail_fog::RetailFogPass;
    match look {
        FogLook::Mudcrab => None,
        FogLook::Retail => Some(
            exterior_params(palette, user_multiplier, look)
                .map_or_else(RetailFogPass::without_fog, RetailFogPass::new),
        ),
    }
}

/// Marks a camera that gets a sky dome and whose clear colour the sky controls.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct SkyCamera;

/// Marks a camera that renders the world and therefore sees its distance fog: the streaming
/// world camera and the fixture cameras that draw converted meshes, terrain and water.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct FogCamera;

/// The dome drawn for one [`SkyCamera`].
#[derive(Component, Debug, Clone, Copy)]
pub struct SkyDome {
    pub camera: Entity,
}

/// The dome's uniform: the colour table the fragment shader interpolates by elevation.
#[derive(ShaderType, Debug, Clone, PartialEq)]
pub struct SkyUniform {
    /// Row elevations in degrees, four rows to a vector.
    pub elevations: [Vec4; 4],
    /// Per row: the sRGB-encoded dome colour and the row's alpha.
    pub colours: [Vec4; 16],
    /// `x`: the palette's linear brightness scale.
    pub brightness: Vec4,
    /// The `skyrim` profile's sky pixel (SPEC-1 section 2.4): `x` is 1 to draw it, `y` is `k` and
    /// `z` is `SkyScale`. All zero for the `mudcrab` dome.
    pub retail: Vec4,
}

impl SkyUniform {
    pub fn new(palette: &SkyPalette) -> Self {
        let mut elevations = [Vec4::ZERO; 4];
        let mut colours = [Vec4::ZERO; 16];
        for (index, row) in DOME_MASKS.iter().enumerate() {
            elevations[index / 4][index % 4] = row.elevation_degrees;
            let colour = mix_row(palette, *row);
            colours[index] = Vec4::new(colour.red, colour.green, colour.blue, colour.alpha);
        }
        Self {
            elevations,
            colours,
            brightness: Vec4::new(palette.brightness, 0.0, 0.0, 0.0),
            retail: Vec4::ZERO,
        }
    }

    /// The `skyrim` dome of the same table: `k x (rows + SkyScale)` on the raw record bytes.
    pub fn with_retail_sky_scale(mut self, sky_scale: f32) -> Self {
        self.retail = Vec4::new(1.0, crate::retail_lighting::OUTPUT_SCALE, sky_scale, 0.0);
        self
    }

    /// The `skyrim` dome of the same table using the constructor image-space `SkyScale`.
    pub fn with_default_retail_sky_scale(self) -> Self {
        self.with_retail_sky_scale(crate::retail_hdr::scene_block(None).sky_scale)
    }
}

#[derive(Asset, TypePath, AsBindGroup, Debug, Clone)]
pub struct SkyMaterial {
    #[uniform(0)]
    pub sky: SkyUniform,
}

impl SkyMaterial {
    pub fn new(palette: &SkyPalette) -> Self {
        Self {
            sky: SkyUniform::new(palette),
        }
    }
}

impl Material for SkyMaterial {
    fn vertex_shader() -> ShaderRef {
        SKY_SHADER.into()
    }

    fn fragment_shader() -> ShaderRef {
        SKY_SHADER.into()
    }

    fn alpha_mode(&self) -> AlphaMode {
        AlphaMode::Blend
    }

    fn depth_bias(&self) -> f32 {
        DOME_SORT_BIAS
    }

    fn enable_prepass() -> bool {
        false
    }

    fn enable_shadows() -> bool {
        false
    }

    fn specialize(
        _pipeline: &MaterialPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        _layout: &MeshVertexBufferLayoutRef,
        _key: MaterialPipelineKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        // Seen from inside, and by mirrored reflection cameras from either side.
        descriptor.primitive.cull_mode = None;
        Ok(())
    }
}

pub struct SkyPlugin;

impl Plugin for SkyPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "shaders/sky.wgsl");
        app.add_plugins((
            MaterialPlugin::<SkyMaterial>::default(),
            crate::underwater::UnderwaterStatePlugin,
        ))
        .init_resource::<SkyPalette>()
        .init_resource::<CameraSpace>()
        .add_systems(
            PostUpdate,
            (spawn_sky_domes, follow_sky_cameras)
                .chain()
                .before(TransformSystems::Propagate),
        )
        .add_systems(
            PostUpdate,
            sky_systems()
                .after(crate::underwater::UnderwaterStateSet)
                .before(VisibilitySystems::VisibilityPropagate),
        );
    }
}

/// A hemisphere of [`DOME_RADIUS`] from the horizon to the zenith, positions only.
pub fn dome_mesh() -> Mesh {
    let mut positions = Vec::with_capacity((DOME_SEGMENTS * DOME_RINGS + 1) as usize);
    for ring in 0..DOME_RINGS {
        let elevation = ring as f32 / DOME_RINGS as f32 * std::f32::consts::FRAC_PI_2;
        let (sin_elevation, cos_elevation) = elevation.sin_cos();
        for segment in 0..DOME_SEGMENTS {
            let azimuth = segment as f32 / DOME_SEGMENTS as f32 * std::f32::consts::TAU;
            let (sin_azimuth, cos_azimuth) = azimuth.sin_cos();
            positions.push([
                DOME_RADIUS * cos_elevation * cos_azimuth,
                DOME_RADIUS * sin_elevation,
                DOME_RADIUS * cos_elevation * sin_azimuth,
            ]);
        }
    }
    let apex = positions.len() as u32;
    positions.push([0.0, DOME_RADIUS, 0.0]);

    let mut indices = Vec::with_capacity((DOME_SEGMENTS * DOME_RINGS * 6) as usize);
    for ring in 0..DOME_RINGS {
        for segment in 0..DOME_SEGMENTS {
            let next = (segment + 1) % DOME_SEGMENTS;
            let a = ring * DOME_SEGMENTS + segment;
            let b = ring * DOME_SEGMENTS + next;
            if ring + 1 == DOME_RINGS {
                indices.extend([a, apex, b]);
            } else {
                let c = (ring + 1) * DOME_SEGMENTS + segment;
                let d = (ring + 1) * DOME_SEGMENTS + next;
                indices.extend([a, c, b, b, c, d]);
            }
        }
    }

    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_indices(Indices::U32(indices))
}

fn spawn_sky_domes(
    mut commands: Commands,
    cameras: Query<(Entity, &Transform), Added<SkyCamera>>,
    palette: Res<SkyPalette>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<SkyMaterial>>,
) {
    for (camera, transform) in &cameras {
        commands.spawn((
            Name::new("Sky dome"),
            SkyDome { camera },
            Mesh3d(meshes.add(dome_mesh())),
            MeshMaterial3d(materials.add(SkyMaterial::new(&palette))),
            Transform::from_translation(transform.translation),
            Visibility::default(),
            NotShadowCaster,
            // The dome always surrounds its camera.
            NoFrustumCulling,
        ));
    }
}

/// Keeps each dome centred on its camera's position; the dome never rotates. The world camera is
/// a root entity, so its `Transform` is its world position.
fn follow_sky_cameras(
    mut commands: Commands,
    cameras: Query<&Transform, (With<SkyCamera>, Without<SkyDome>)>,
    mut domes: Query<(Entity, &SkyDome, &mut Transform)>,
) {
    for (entity, dome, mut transform) in &mut domes {
        match cameras.get(dome.camera) {
            Ok(camera) => {
                if transform.translation != camera.translation {
                    transform.translation = camera.translation;
                }
            }
            Err(_) => commands.entity(entity).despawn(),
        }
    }
}

/// The palette with the player's sky-brightness multiplier applied.
fn scaled_palette(
    palette: &SkyPalette,
    settings: Option<&crate::settings::RenderingSettings>,
) -> SkyPalette {
    let mut scaled = *palette;
    if let Some(settings) = settings {
        scaled.brightness *= settings.sky_brightness_scale;
    }
    scaled
}

#[allow(
    clippy::too_many_arguments,
    reason = "a Bevy system: each argument is a resource or query it reads"
)]
fn apply_sky(
    palette: Res<SkyPalette>,
    space: Res<CameraSpace>,
    mut cameras: Query<&mut Camera, With<SkyCamera>>,
    mut domes: Query<(&MeshMaterial3d<SkyMaterial>, &mut Visibility), With<SkyDome>>,
    mut materials: ResMut<Assets<SkyMaterial>>,
    settings: Option<Res<crate::settings::RenderingSettings>>,
    underwater: Res<crate::underwater::UnderwaterState>,
    retail: RetailSkyInputs,
) {
    let adjusted_palette = scaled_palette(&palette, settings.as_deref());
    let look = retail.look();
    // SPEC-2 amendment: the `skyrim` clear uses fog far colour multiplied by 0.83332998.
    let sky_clear = match look {
        FogLook::Mudcrab => adjusted_palette.clear_colour(*space),
        FogLook::Retail => retail.clear_colour(&adjusted_palette, *space),
    };
    // Under the surface retail fogs every pixel, the sky included, to the water's fog colour
    // (RF-WATER-052). The underwater post-pass does that from the depth, but a pixel on the edge of
    // alpha-tested leaves mixes leaf and sky after the multisample resolve, and the pass can only
    // fog it by the nearest sample's depth: the sky share of that pixel would stay the bright sky
    // colour as a pale fringe. So the sky itself is already the fog colour: no dome, and the fog
    // colour as the clear colour.
    let below = settings
        .as_deref()
        .is_none_or(|settings| settings.fog)
        .then(|| underwater.fog())
        .flatten();
    let clear = below.map_or(sky_clear, |fog| match look {
        FogLook::Mudcrab => fog.color,
        FogLook::Retail => {
            // colour-space: SPEC-1 section 1, raw bytes already in LinearRgba
            let linear = fog.color.to_linear();
            let scale = crate::retail_lighting::CLEAR_COLOUR_SCALE;
            Color::LinearRgba(LinearRgba::rgb(
                linear.red * scale,
                linear.green * scale,
                linear.blue * scale,
            ))
        }
    });
    for mut camera in &mut cameras {
        let current = match camera.clear_color {
            ClearColorConfig::Custom(colour) => Some(colour),
            _ => None,
        };
        if current != Some(clear) {
            camera.clear_color = ClearColorConfig::Custom(clear);
        }
    }
    let visibility = match (
        *space,
        settings.as_ref().is_none_or(|settings| settings.sky),
    ) {
        _ if below.is_some() => Visibility::Hidden,
        (CameraSpace::Exterior, true) => Visibility::Inherited,
        _ => Visibility::Hidden,
    };
    for (material, mut dome_visibility) in &mut domes {
        dome_visibility.set_if_neq(visibility);
        let mut sky = SkyUniform::new(&adjusted_palette);
        if look == FogLook::Retail {
            sky = sky.with_retail_sky_scale(retail.sky_scale());
        }
        if materials
            .get(&material.0)
            .is_some_and(|current| current.sky != sky)
            && let Some(mut sky_material) = materials.get_mut(&material.0)
        {
            sky_material.sky = sky;
        }
    }
}

/// What the `skyrim` profile adds to the sky: the profile, the image space's `SkyScale` and the
/// interior fog whose far colour an interior frame clears to.
#[derive(bevy::ecs::system::SystemParam)]
struct RetailSkyInputs<'w> {
    profile: Option<Res<'w, crate::visual_profile::VisualProfile>>,
    image_space: Option<Res<'w, crate::retail_hdr::RetailImageSpace>>,
    interior_fog: Option<Res<'w, crate::world::environment::interior::InteriorRetailFog>>,
}

impl RetailSkyInputs<'_> {
    fn look(&self) -> FogLook {
        self.profile
            .as_deref()
            .map_or(FogLook::Mudcrab, |profile| FogLook::of(*profile))
    }

    fn sky_scale(&self) -> f32 {
        crate::retail_hdr::scene_block(self.image_space.as_deref()).sky_scale
    }

    fn clear_colour(&self, palette: &SkyPalette, space: CameraSpace) -> Color {
        let far = match space {
            CameraSpace::Exterior => palette.fog_colours(FogLook::Retail).1.to_linear(),
            CameraSpace::Interior => self.interior_fog.as_deref().and_then(|fog| fog.0).map_or(
                LinearRgba::BLACK,
                |fog| {
                    let [r, g, b] = fog.far_rgb;
                    LinearRgba::rgb(r, g, b)
                },
            ),
        };
        let scale = crate::retail_lighting::CLEAR_COLOUR_SCALE;
        Color::LinearRgba(LinearRgba::rgb(
            far.red * scale,
            far.green * scale,
            far.blue * scale,
        ))
    }
}

/// Follows the game clock: rebuilds the palette from the active weather at the clock's hour, so
/// the sky and fog colours and the fog distances change with the part of the day. Without a
/// weather record (a fixture run) the palette is a fixed look and nothing changes with the hour.
/// The palette is written only when it differs, so its change tick stays quiet at a frozen clock.
fn drive_sky_palette(
    clock: Option<Res<crate::sun::GameClock>>,
    source: Option<Res<crate::color_pipeline::SceneGradeSource>>,
    preset: Option<Res<crate::color_pipeline::SceneVisualPreset>>,
    mut palette: ResMut<SkyPalette>,
) {
    let (Some(clock), Some(source), Some(preset)) = (clock, source, preset) else {
        return;
    };
    if source.weather.is_none() {
        return;
    }
    palette.set_if_neq(source.sky_palette(*preset, clock.hour));
}

/// The missing lighting rows of `weather_id` not yet logged. Each `(weather_id, omission)` pair
/// is returned once.
fn unreported_weather_omissions<'a>(
    reported: &mut std::collections::HashSet<(u32, String)>,
    weather_id: u32,
    omissions: &'a [String],
) -> Vec<&'a str> {
    omissions
        .iter()
        .filter(|omission| reported.insert((weather_id, (*omission).clone())))
        .map(String::as_str)
        .collect()
}

/// Follows the game clock: sets the exterior sun and ambient from the active weather at the
/// clock's hour (#653).
///
/// The static findings found no sun/moon switch and no night fade (RF-SUN-005,
/// `skyrim_decomp#1003` G02, amended by `skyrim_decomp#1080`; unverified at run time). The night
/// look comes from the record's `NAM0` Sunlight colour and the `DALC` cube in their night slots,
/// mixed by the same day-part weights as the sky (`WeatherSky::lighting_at`). No night factor
/// exists.
///
/// The values are retail's (SPEC-1 sections 2.3 to 2.5): the sun is the weather's bytes / 255,
/// with no sRGB decode, times the image space's `SunlightScale`
/// ([`crate::retail_lighting::sun_illuminance`]), and the ambient is the whole `DALC` cube
/// ([`DirectionalAmbientCube`]) at a brightness of 1, so a surface reads the ambient of its own
/// normal. The flat ambient colour (the cube's mean) serves only what Bevy's own shaders draw.
///
/// This runs under the `skyrim` profile only. `mudcrab` keeps its fixed look. When an active
/// weather lacks any `NAM0` Sunlight colour or `DALC` block, this system writes the fixed day
/// light ([`WeatherLighting::default`], `STAND-IN(#1007): fixed day light replaces an incomplete
/// weather record`) instead of keeping the previous weather's colours, matching `DistantTree` LOD
/// ([`WeatherLighting::retail_flat_colours`]), and warns once per weather and missing row. A
/// weatherless fixture run (`SceneGradeSource::weather` is `None`) leaves the built-in light as
/// it is. A sun that holds an interior key light (`ExteriorSunState`) is not touched, and the
/// ambient stays with it: the interior system owns both until the player returns outside. Values are
/// written only when they differ, so a frozen clock leaves both change ticks quiet.
///
/// The settings' sun colour, strength and ambient controls have no effect under `skyrim` (#1006):
/// only the sun's on and off switch does.
#[allow(
    clippy::too_many_arguments,
    reason = "a Bevy system: each argument is a resource or query it reads"
)]
pub(crate) fn drive_exterior_lighting(
    clock: Option<Res<crate::sun::GameClock>>,
    source: Option<Res<crate::color_pipeline::SceneGradeSource>>,
    image_space: Option<Res<crate::retail_hdr::RetailImageSpace>>,
    settings: Option<Res<crate::settings::RenderingSettings>>,
    mut suns: Query<
        &mut DirectionalLight,
        (
            With<crate::world::environment::interior::WorldSun>,
            Without<crate::world::environment::interior::ExteriorSunState>,
        ),
    >,
    ambient: Option<ResMut<GlobalAmbientLight>>,
    cube: Option<ResMut<DirectionalAmbientCube>>,
    mut reported_omissions: Local<std::collections::HashSet<(u32, String)>>,
) {
    let (Some(clock), Some(source)) = (clock, source) else {
        return;
    };
    if source.profile != crate::visual_profile::VisualProfile::Skyrim {
        return;
    }
    let Some(weather) = source.weather.as_ref() else {
        return;
    };
    if suns.is_empty() {
        return;
    }
    let lighting = if let Some(lighting) = weather.lighting_at(clock.hour) {
        lighting
    } else {
        let weather_name = weather.editor_id.as_deref();
        for omission in unreported_weather_omissions(
            &mut reported_omissions,
            weather.form_id,
            &weather.lighting_omissions,
        ) {
            if let Some(editor_id) = weather_name {
                warn!(
                    weather = editor_id,
                    form_id = format_args!("{:08X}", weather.form_id),
                    "exterior lighting uses the fixed day light at every hour: the weather record has no {omission} (#1007)"
                );
            } else {
                warn!(
                    form_id = format_args!("{:08X}", weather.form_id),
                    "exterior lighting uses the fixed day light at every hour: the weather record has no {omission} (#1007)"
                );
            }
        }
        // STAND-IN(#1007): the fixed day light replaces an incomplete weather record at every hour so
        // near objects match tree LOD and never keep the previous weather's colours.
        WeatherLighting::default()
    };
    let sunlight_scale = crate::retail_hdr::scene_block(image_space.as_deref()).sunlight_scale;
    let sun_on = settings.as_deref().is_none_or(|settings| settings.sun);
    let illuminance = if sun_on {
        crate::retail_lighting::sun_illuminance(sunlight_scale)
    } else {
        0.0
    };
    let colour = crate::retail_lighting::raw_colour(lighting.sunlight);
    for mut sun in &mut suns {
        if sun.color != colour || sun.illuminance != illuminance {
            sun.color = colour;
            sun.illuminance = illuminance;
        }
    }
    // The near ambient is the whole `DALC` cube by normal (SPEC-1 section 2.5). Indoors the
    // interior system writes the cube of the cell.
    let faces = lighting.directional_ambient();
    if let Some(mut ambient) = ambient {
        let color = Color::linear_rgb(faces.mean.x, faces.mean.y, faces.mean.z);
        if ambient.color != color || ambient.brightness != 1.0 {
            ambient.color = color;
            ambient.brightness = 1.0;
        }
    }
    if let Some(mut cube) = cube {
        cube.set_if_neq(faces);
    }
}

/// The sky systems that read the frame's underwater state, in order: sky, then the water's copy
/// of the sky, then fog. `apply_fog` reads `InteriorFog`, which `EnvironmentSet` writes in the
/// same schedule, so it runs after that set: a door or room crossing changes the fog in the same
/// frame as the light.
fn sky_systems() -> ScheduleConfigs<ScheduleSystem> {
    (
        drive_sky_palette,
        // After the interior system: an interior frame clears to its fog colour, and the dome
        // reads the scene's image space.
        apply_sky.after(crate::world::environment::interior::EnvironmentSet),
        sync_water_sky,
        apply_fog.after(crate::world::environment::interior::EnvironmentSet),
        // After the interior system: it owns the sun and ambient while the player is indoors.
        drive_exterior_lighting.after(crate::world::environment::interior::EnvironmentSet),
    )
        .chain()
}

/// Points every exterior water material at the sky the camera sees, so the water reflects the dome
/// as it is now (the weather's colours and the player's brightness). Only a material whose sky
/// differs is written.
fn sync_water_sky(
    palette: Res<SkyPalette>,
    settings: Option<Res<crate::settings::RenderingSettings>>,
    retail: RetailSkyInputs,
    materials: Option<ResMut<Assets<crate::render::WaterMaterial>>>,
    mut ids: Local<Vec<AssetId<crate::render::WaterMaterial>>>,
) {
    let Some(mut materials) = materials else {
        return;
    };
    let mut sky = SkyUniform::new(&scaled_palette(&palette, settings.as_deref()));
    if retail.look() == FogLook::Retail {
        sky = sky.with_retail_sky_scale(retail.sky_scale());
    }
    ids.clear();
    ids.extend(materials.ids());
    for &id in ids.iter() {
        let stale = materials.get(id).is_some_and(|material| {
            material.extension.reflects_sky() && !material.extension.sky_matches(&sky)
        });
        if stale && let Some(mut material) = materials.get_mut(id) {
            material.extension = material.extension.clone().with_sky(Some(&sky));
        }
    }
}

/// Gives every [`FogCamera`] the weather's distance fog outside. Inside an interior it gives the
/// cell fog of sky modes 1 and 2 (`InteriorFog`), or no fog when there is none. Under water it
/// gives neither (RF-WATER-031). The component is written only when the wanted fog differs from
/// the camera's.
///
/// Under the `skyrim` profile the exterior fog is two parts (#891): the camera's `DistanceFog`
/// holds Bevy's `PowerRampBlended` mode, which fogs the blended draws in their own shaders, and a
/// [`crate::retail_fog::RetailFogPass`] fogs the opaque scene in one full-screen pass. Under
/// `mudcrab` the camera has `DistanceFog` with `PowerRamp` for every draw and no pass.
#[allow(
    clippy::too_many_arguments,
    reason = "a Bevy system: each argument is a resource or query it reads"
)]
fn apply_fog(
    mut commands: Commands,
    palette: Res<SkyPalette>,
    space: Res<CameraSpace>,
    cameras: crate::retail_fog::FogCameraQuery,
    settings: Option<Res<crate::settings::RenderingSettings>>,
    interior_fog: Option<Res<crate::world::environment::interior::InteriorFog>>,
    underwater: Res<crate::underwater::UnderwaterState>,
    profile: Option<Res<crate::visual_profile::VisualProfile>>,
    interior_retail_fog: Option<Res<crate::world::environment::interior::InteriorRetailFog>>,
    config: Option<Res<crate::config::EngineConfig>>,
) {
    let fog_on = settings.as_deref().is_none_or(|settings| settings.fog);
    let look = profile
        .as_deref()
        .map_or(FogLook::Mudcrab, |profile| FogLook::of(*profile));
    let mut wanted_pass = None;
    let wanted = match (*space, fog_on) {
        // Below the surface retail replaces the view with the water's own fog (RF-WATER-031), which
        // the underwater post-pass draws over the whole frame; the exterior fog would fog it twice.
        _ if underwater.fog().is_some() => None,
        (CameraSpace::Exterior, true) => {
            // The fog is the clear colour, so it takes the same brightness scale as the sky.
            let scaled = scaled_palette(&palette, settings.as_deref());
            // The player's multiplier scales the authored weather density once.
            let user_multiplier = settings
                .as_deref()
                .map_or(1.0, |settings| settings.fog_density_scale);
            wanted_pass = retail_fog_pass(&scaled, user_multiplier, look);
            exterior_fog(&scaled, user_multiplier, look)
        }
        // Under `skyrim` an interior takes the same power ramp and composite as an exterior
        // (SPEC-1 section 8).
        (CameraSpace::Interior, true) if look == FogLook::Retail => {
            let params = interior_retail_fog.as_deref().and_then(|fog| fog.0);
            wanted_pass = Some(params.map_or_else(
                crate::retail_fog::RetailFogPass::without_fog,
                crate::retail_fog::RetailFogPass::new,
            ));
            params.filter(|params| params.is_drawn()).map(|params| {
                distance_fog(
                    &params,
                    look,
                    Color::NONE,
                    DistanceFog::default().directional_light_exponent,
                )
            })
        }
        // Sky modes 1 and 2 fog an interior with the cell's own fog (RF-LIGHT-CPU-013).
        (CameraSpace::Interior, true) => interior_fog
            .as_deref()
            .and_then(|fog| fog.0)
            .map(|fog| fog.distance_fog()),
        // With the fog toggle off retail still composites, with the no-fog record.
        (_, false) if look == FogLook::Retail => {
            wanted_pass = Some(crate::retail_fog::RetailFogPass::without_fog());
            None
        }
        _ => None,
    };
    if let Some(config) = config.as_deref()
        && let Some(pass) = wanted_pass
    {
        let no_fog = crate::retail_fog::RetailFogPass::without_fog();
        if !config.retail_hdr.sao_apply_fog || pass == no_fog {
            // STAND-IN(#361): leave the scene in place when both effects are off.
            // The output encoding of the generic copy in SPEC-2 section 3 is unverified.
            wanted_pass = config.retail_hdr.sao_enabled.then_some(no_fog);
        }
    }
    for (camera, current, current_pass) in &cameras {
        if current_pass != wanted_pass.as_ref() {
            match wanted_pass {
                Some(pass) => commands.entity(camera).insert(pass),
                None => commands
                    .entity(camera)
                    .remove::<crate::retail_fog::RetailFogPass>(),
            };
        }
        let up_to_date = match (&wanted, current) {
            (Some(fog), Some(current)) => same_fog(current, fog),
            (None, None) => true,
            _ => false,
        };
        if up_to_date {
            continue;
        }
        match &wanted {
            Some(fog) => commands.entity(camera).insert(fog.clone()),
            None => commands.entity(camera).remove::<DistanceFog>(),
        };
    }
}

/// Whether a camera already carries the fog the sky asks for. `DistanceFog` is not `PartialEq`,
/// so the fields the engine sets are compared one by one.
fn same_fog(current: &DistanceFog, wanted: &DistanceFog) -> bool {
    if current.color != wanted.color
        || current.directional_light_color != wanted.directional_light_color
    {
        return false;
    }
    match (&current.falloff, &wanted.falloff) {
        (
            FogFalloff::Linear {
                start: current_start,
                end: current_end,
            },
            FogFalloff::Linear {
                start: wanted_start,
                end: wanted_end,
            },
        ) => current_start == wanted_start && current_end == wanted_end,
        (
            FogFalloff::PowerRamp {
                start: current_start,
                end: current_end,
                power: current_power,
                near_color: current_near,
            },
            FogFalloff::PowerRamp {
                start: wanted_start,
                end: wanted_end,
                power: wanted_power,
                near_color: wanted_near,
            },
        )
        | (
            FogFalloff::PowerRampBlended {
                start: current_start,
                end: current_end,
                power: current_power,
                near_color: current_near,
            },
            FogFalloff::PowerRampBlended {
                start: wanted_start,
                end: wanted_end,
                power: wanted_power,
                near_color: wanted_near,
            },
        ) => {
            current_start == wanted_start
                && current_end == wanted_end
                && current_power == wanted_power
                && current_near == wanted_near
        }
        _ => false,
    }
}

/// A grade source whose weather has distinct sun colours and `DALC` cubes in every slot: sunlight
/// 200,190,180 by day and 10,20,40 by night, ambient faces dim at night. Test data only.
#[cfg(test)]
pub(crate) fn lit_test_source(
    profile: crate::visual_profile::VisualProfile,
) -> crate::color_pipeline::SceneGradeSource {
    use crate::weather_sky::WeatherSky;
    use crate::world::environment::{DirectionalAmbient, TimeOfDay, Weather, WeatherFog};
    let mut weather = Weather {
        fog: WeatherFog::default(),
        ..Default::default()
    };
    for (time, sun, face) in [
        (TimeOfDay::Sunrise, [100, 80, 60], 60_u8),
        (TimeOfDay::Day, [200, 190, 180], 120),
        (TimeOfDay::Sunset, [180, 120, 90], 90),
        (TimeOfDay::Night, [10, 20, 40], 20),
    ] {
        for name in ["sky_upper", "sky_lower", "horizon", "fog_near", "fog_far"] {
            weather
                .colors
                .insert((name.to_owned(), time), [90, 100, 110]);
        }
        weather.colors.insert(("sunlight".to_owned(), time), sun);
        weather.directional_ambient.insert(
            time,
            DirectionalAmbient {
                colors: [[face, face + 1, face + 2]; 6],
                ..Default::default()
            },
        );
    }
    let timing = crate::sun::SunTiming([33, 60, 96, 123]);
    crate::color_pipeline::SceneGradeSource::default().with_weather(
        profile,
        Some(WeatherSky::from_weather(0x81A, &weather, timing).unwrap()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPSILON: f32 = 1.0e-5;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < EPSILON,
            "expected {expected}, got {actual}"
        );
    }

    fn assert_mask(elevation: f32, horizon: f32, lower: f32, upper: f32, alpha: f32) {
        let mask = dome_mask(elevation);
        assert_close(mask.horizon, horizon);
        assert_close(mask.lower, lower);
        assert_close(mask.upper, upper);
        assert_close(mask.alpha, alpha);
    }

    #[test]
    fn dome_mask_returns_every_measured_row_at_its_elevation() {
        for row in DOME_MASKS {
            assert_mask(
                row.elevation_degrees,
                row.horizon,
                row.lower,
                row.upper,
                row.alpha,
            );
        }
        // The fade and the zenith, spelled out.
        assert_mask(0.0, 1.0, 0.0, 0.0, 0.0);
        assert_mask(2.1, 1.0, 0.0, 0.0, 1.0);
        assert_mask(90.0, 0.0, 0.0, 1.0, 1.0);
    }

    #[test]
    fn dome_mask_rows_rise_in_elevation() {
        for pair in DOME_MASKS.windows(2) {
            assert!(pair[0].elevation_degrees < pair[1].elevation_degrees);
        }
    }

    #[test]
    fn dome_mask_interpolates_linearly_between_rows() {
        // Halfway through the fade from 0.5 to 1.5 degrees.
        assert_mask(1.0, 1.0, 0.0, 0.0, 0.51);
        // Halfway from 26.8 to 34.9 degrees.
        assert_mask(30.85, 0.0, 0.62, 0.445, 1.0);
    }

    #[test]
    fn dome_mask_holds_the_end_rows_outside_the_table() {
        assert_mask(-10.0, 1.0, 0.0, 0.0, 0.0);
        assert_mask(f32::NAN, 1.0, 0.0, 0.0, 0.0);
        assert_mask(120.0, 0.0, 0.0, 1.0, 1.0);
    }

    fn assert_srgb_u8(colour: Srgba, expected: [f32; 3], alpha: f32) {
        assert!(
            (colour.red * 255.0 - expected[0]).abs() < 1.0e-3
                && (colour.green * 255.0 - expected[1]).abs() < 1.0e-3
                && (colour.blue * 255.0 - expected[2]).abs() < 1.0e-3,
            "expected {expected:?}, got {:?}",
            [
                colour.red * 255.0,
                colour.green * 255.0,
                colour.blue * 255.0
            ]
        );
        assert_close(colour.alpha, alpha);
    }

    #[test]
    fn skyrim_clear_day_matches_the_weather_record() {
        let palette = SkyPalette::SKYRIM_CLEAR_DAY;
        assert_eq!(palette.upper, Color::srgb_u8(21, 77, 117));
        assert_eq!(palette.lower, Color::srgb_u8(60, 135, 183));
        assert_eq!(palette.horizon, Color::srgb_u8(125, 163, 183));
        assert_eq!(palette.fog_near, Color::srgb_u8(35, 98, 124));
        assert_eq!(palette.fog_far, Color::srgb_u8(116, 168, 203));
        assert_eq!(palette.brightness, 1.0);
        assert_eq!(SkyPalette::default(), palette);
    }

    #[test]
    fn skyrim_clear_day_mixes_horizon_lower_and_upper_by_elevation() {
        let palette = SkyPalette::SKYRIM_CLEAR_DAY;
        // Pure Horizon, transparent at the horizon line and opaque from 2.1 degrees.
        assert_srgb_u8(palette.dome_colour(0.0), [125.0, 163.0, 183.0], 0.0);
        assert_srgb_u8(palette.dome_colour(2.1), [125.0, 163.0, 183.0], 1.0);
        // 0.49 Horizon + 0.573 Sky-Lower.
        assert_srgb_u8(
            palette.dome_colour(9.7),
            [
                0.49 * 125.0 + 0.573 * 60.0,
                0.49 * 163.0 + 0.573 * 135.0,
                0.49 * 183.0 + 0.573 * 183.0,
            ],
            1.0,
        );
        // 0.02 Horizon + Sky-Lower + 0.016 Sky-Upper.
        assert_srgb_u8(
            palette.dome_colour(18.0),
            [
                0.02 * 125.0 + 60.0 + 0.016 * 21.0,
                0.02 * 163.0 + 135.0 + 0.016 * 77.0,
                0.02 * 183.0 + 183.0 + 0.016 * 117.0,
            ],
            1.0,
        );
        // Pure Sky-Upper at the zenith.
        assert_srgb_u8(palette.dome_colour(90.0), [21.0, 77.0, 117.0], 1.0);
    }

    #[test]
    fn shader_table_holds_the_mixed_rows_in_order() {
        let palette = SkyPalette {
            brightness: 0.5,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        let uniform = SkyUniform::new(&palette);
        for (index, row) in DOME_MASKS.iter().enumerate() {
            assert_eq!(
                uniform.elevations[index / 4][index % 4],
                row.elevation_degrees
            );
            let colour = palette.dome_colour(row.elevation_degrees);
            assert_eq!(
                uniform.colours[index],
                Vec4::new(colour.red, colour.green, colour.blue, colour.alpha)
            );
        }
        assert_eq!(uniform.brightness.x, 0.5);
    }

    #[test]
    fn clear_colour_is_fog_far_outside_and_black_inside() {
        let palette = SkyPalette::SKYRIM_CLEAR_DAY;
        let outside = palette.clear_colour(CameraSpace::Exterior).to_srgba();
        assert_srgb_u8(outside, [116.0, 168.0, 203.0], 1.0);
        assert_eq!(palette.clear_colour(CameraSpace::Interior), Color::BLACK);
        assert_eq!(CameraSpace::of(CellKey::Interior(7)), CameraSpace::Interior);
        assert_eq!(
            CameraSpace::of(CellKey::Exterior {
                worldspace_id: 0x3c,
                grid_x: 1,
                grid_y: -2,
            }),
            CameraSpace::Exterior
        );
    }

    #[test]
    fn dome_mesh_is_a_hemisphere_from_the_horizon_to_the_zenith() {
        let mesh = dome_mesh();
        let Some(bevy::mesh::VertexAttributeValues::Float32x3(positions)) =
            mesh.attribute(Mesh::ATTRIBUTE_POSITION)
        else {
            panic!("dome mesh has no positions");
        };
        for position in positions {
            let length = Vec3::from_array(*position).length();
            assert!((length - DOME_RADIUS).abs() < DOME_RADIUS * 1.0e-5);
            assert!(position[1] >= 0.0);
        }
        assert!(
            positions
                .iter()
                .any(|position| position[1].abs() < f32::EPSILON)
        );
        assert!(positions.contains(&[0.0, DOME_RADIUS, 0.0]));
        let Some(Indices::U32(indices)) = mesh.indices() else {
            panic!("dome mesh has no indices");
        };
        assert_eq!(indices.len() % 3, 0);
        assert!(
            indices
                .iter()
                .all(|&index| (index as usize) < positions.len())
        );
    }

    #[test]
    fn exterior_waters_follow_the_sky_and_interior_waters_have_none() {
        use crate::render::{WaterExtension, WaterMaterial};
        let mut app = App::new();
        app.init_resource::<Assets<WaterMaterial>>()
            .init_resource::<SkyPalette>()
            .add_systems(Update, sync_water_sky);
        let stale = SkyUniform::new(&SkyPalette {
            brightness: 0.25,
            ..SkyPalette::default()
        });
        let (outside, inside) = {
            let mut materials = app.world_mut().resource_mut::<Assets<WaterMaterial>>();
            let material = |extension| WaterMaterial {
                base: StandardMaterial::default(),
                extension,
            };
            (
                materials.add(material(WaterExtension::default().with_sky(Some(&stale)))),
                materials.add(material(WaterExtension::default())),
            )
        };
        app.update();
        let current = SkyUniform::new(&SkyPalette::default());
        let materials = app.world().resource::<Assets<WaterMaterial>>();
        assert!(
            materials
                .get(&outside)
                .unwrap()
                .extension
                .sky_matches(&current)
        );
        // An interior water has no sky to follow and keeps its flat reflection colour.
        assert!(!materials.get(&inside).unwrap().extension.reflects_sky());
    }

    #[test]
    fn below_the_surface_the_sky_is_the_fog_colour_and_the_dome_is_hidden() {
        use crate::underwater::{UnderwaterFog, UnderwaterState};
        let mut app = sky_app();
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), SkyCamera))
            .id();
        app.update();
        let clear = |app: &App| match app.world().get::<Camera>(camera).unwrap().clear_color {
            ClearColorConfig::Custom(colour) => colour,
            _ => panic!("the sky camera clears to a colour"),
        };
        let above = clear(&app);
        let fog = UnderwaterFog {
            color: Color::srgb(0.1, 0.2, 0.05),
            near: -500.0,
            far: 1600.0,
            source: crate::underwater::UnderwaterFogSource::NoRecord,
        };
        app.insert_resource(UnderwaterState::below(fog));
        app.update();
        assert_eq!(clear(&app), fog.color);
        let (_, _, _, visibility) = only_dome(&mut app);
        assert_eq!(visibility, Visibility::Hidden);
        // Out of the water the sky comes back.
        app.insert_resource(UnderwaterState::default());
        app.update();
        assert_eq!(clear(&app), above);
    }

    #[test]
    fn exterior_waters_follow_retail_sky_scale_under_skyrim() {
        use crate::render::{WaterExtension, WaterMaterial};
        let mut app = App::new();
        app.init_resource::<Assets<WaterMaterial>>()
            .init_resource::<SkyPalette>()
            .insert_resource(crate::visual_profile::VisualProfile::Skyrim)
            .add_systems(Update, sync_water_sky);
        let stale = SkyUniform::new(&SkyPalette::default());
        let water = app
            .world_mut()
            .resource_mut::<Assets<WaterMaterial>>()
            .add(WaterMaterial {
                base: StandardMaterial::default(),
                extension: WaterExtension::default().with_sky(Some(&stale)),
            });
        app.update();
        let expected_scale = crate::retail_hdr::scene_block(None).sky_scale;
        let expected =
            SkyUniform::new(&SkyPalette::default()).with_retail_sky_scale(expected_scale);
        let materials = app.world().resource::<Assets<WaterMaterial>>();
        assert!(
            materials
                .get(&water)
                .unwrap()
                .extension
                .sky_matches(&expected)
        );
    }

    #[test]
    fn below_the_surface_under_skyrim_scales_raw_fog_by_clear_colour_scale() {
        use crate::underwater::{UnderwaterFog, UnderwaterFogSource, UnderwaterState};
        let mut app = sky_app();
        app.insert_resource(crate::visual_profile::VisualProfile::Skyrim);
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), SkyCamera))
            .id();
        let fog = UnderwaterFog {
            color: Color::linear_rgb(0.12, 0.18, 0.09),
            near: -500.0,
            far: 1600.0,
            source: UnderwaterFogSource::NoRecord,
        };
        app.insert_resource(UnderwaterState::below(fog));
        app.update();
        let clear = match app.world().get::<Camera>(camera).unwrap().clear_color {
            ClearColorConfig::Custom(colour) => colour.to_linear(),
            _ => panic!("the sky camera clears to a colour"),
        };
        let scale = crate::retail_lighting::CLEAR_COLOUR_SCALE;
        assert!((clear.red - 0.12 * scale).abs() < 1e-6);
        assert!((clear.green - 0.18 * scale).abs() < 1e-6);
        assert!((clear.blue - 0.09 * scale).abs() < 1e-6);
    }

    /// Resurfacing restores the exterior sky and fog in the frame the camera moves.
    #[test]
    fn sky_plugin_restores_the_exterior_on_the_resurfacing_frame() {
        use crate::{
            settings::RenderingSettings,
            world::{
                cache::TerrainSnapshot,
                components::{StreamingCamera, WaterSurface},
                water::FlatWaterBody,
            },
        };
        use bevy::{
            asset::AssetPlugin, camera::visibility::VisibilityPlugin, mesh::MeshPlugin,
            transform::TransformPlugin,
        };

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            AssetPlugin::default(),
            MeshPlugin,
            TransformPlugin,
            VisibilityPlugin,
            SkyPlugin,
        ))
        .insert_resource(RenderingSettings {
            sky: true,
            fog: true,
            ..default()
        });
        let water = FlatWaterBody::from_terrain(
            CellKey::Exterior {
                worldspace_id: 60,
                grid_x: 0,
                grid_y: 0,
            },
            &TerrainSnapshot {
                cell_id: 1,
                width: 33,
                height: 33,
                heights: vec![-100.0; 33 * 33],
                normals: vec![],
                vertex_colors: vec![],
                layers: vec![],
                water_height: Some(0.0),
                water_type_form_id: None,
                land_hide_flags: 0,
            },
        )
        .expect("complete flat water body");
        app.world_mut()
            .spawn((WaterSurface, water, Transform::default()));
        let camera = app
            .world_mut()
            .spawn((
                Camera::default(),
                Projection::Perspective(PerspectiveProjection::default()),
                Transform::from_xyz(0.0, -10.0, 0.0),
                StreamingCamera,
                SkyCamera,
                FogCamera,
            ))
            .id();

        // Settle the submerged state even with the previous frame's underwater state.
        app.update();
        app.update();
        let (dome, _, _, visibility) = only_dome(&mut app);
        assert_eq!(visibility, Visibility::Hidden);
        assert!(app.world().get::<DistanceFog>(camera).is_none());

        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .y = 10.0;
        app.update();

        let world = app.world();
        let palette = world.resource::<SkyPalette>();
        let ClearColorConfig::Custom(clear) = world.get::<Camera>(camera).unwrap().clear_color
        else {
            panic!("the sky camera clears to a custom colour");
        };
        assert_eq!(
            clear,
            palette.clear_colour(CameraSpace::Exterior),
            "exterior clear colour on the resurfacing frame",
        );
        let fog = world
            .get::<DistanceFog>(camera)
            .expect("exterior fog on the resurfacing frame");
        assert!(same_fog(fog, &fog_for(palette).unwrap()));
        assert!(
            world.get::<InheritedVisibility>(dome).unwrap().get(),
            "the dome's visibility propagates on the resurfacing frame",
        );
    }

    fn sky_app() -> App {
        let mut app = App::new();
        app.init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<SkyMaterial>>()
            .init_resource::<SkyPalette>()
            .init_resource::<CameraSpace>()
            .init_resource::<crate::underwater::UnderwaterState>()
            .add_systems(
                Update,
                (spawn_sky_domes, follow_sky_cameras, apply_sky, apply_fog).chain(),
            );
        app
    }

    /// `apply_fog` reads `InteriorFog`, which `apply_interior_lighting` writes, so the two
    /// conflict. Only an ordering edge keeps the fog from lagging a frame behind the light, and a
    /// behavioural test cannot tell the edge from a lucky executor order. This test builds the
    /// schedule and fails if any pair of systems is unordered while both touch `InteriorFog`.
    /// (System names are hidden without Bevy's `debug` feature, so the resource identifies them.)
    #[test]
    fn systems_that_touch_interior_fog_are_ordered() {
        use crate::world::environment::interior::{InteriorEnvironmentPlugin, InteriorFog};
        let mut app = App::new();
        app.add_plugins(InteriorEnvironmentPlugin).add_systems(
            PostUpdate,
            sky_systems().before(TransformSystems::Propagate),
        );
        let fog = app.world().component_id::<InteriorFog>().unwrap();
        // `initialize` creates resources of its own, so the schedules leave the world first.
        let mut schedules = app
            .world_mut()
            .remove_resource::<bevy::ecs::schedule::Schedules>()
            .unwrap();
        let schedule = schedules.get_mut(PostUpdate).unwrap();
        schedule.initialize(app.world_mut()).unwrap();
        let unordered = schedule
            .graph()
            .conflicting_systems()
            .0
            .iter()
            .filter(|(_, _, resources)| resources.contains(&fog))
            .count();
        assert_eq!(unordered, 0, "systems that touch InteriorFog are unordered");
    }

    /// `apply_fog` reads the `InteriorFog` that `EnvironmentSet` writes in the same schedule:
    /// with both plugins' systems, one door crossing (exterior to a fogged interior) and one room
    /// crossing (into a room template with other fog colours) each fog the camera in the same
    /// frame.
    #[test]
    fn interior_fog_applies_in_the_frame_the_environment_changes() {
        interior_fog_crossing_frames();
    }

    fn interior_fog_crossing_frames() {
        use crate::streaming::ActiveSpace;
        use crate::world::components::StreamingCamera;
        use crate::world::environment::{EnvironmentCatalog, interior::InteriorEnvironmentPlugin};
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        converter::esm::exporter::create_tables(&connection).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS room_bounds (
                     ref_id INTEGER PRIMARY KEY, cell_id INTEGER NOT NULL,
                     pos_x REAL NOT NULL, pos_y REAL NOT NULL, pos_z REAL NOT NULL,
                     rot_x REAL NOT NULL, rot_y REAL NOT NULL, rot_z REAL NOT NULL,
                     half_x REAL NOT NULL, half_y REAL NOT NULL, half_z REAL NOT NULL,
                     lighting_template_id INTEGER, image_space_id INTEGER,
                     flags INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO cell_environment(cell_id,data_flags) VALUES(77,1);
                 INSERT INTO cell_lighting(cell_id,xcll_size,inherit_flags,fog_near_r,
                    fog_near_g,fog_near_b,fog_near,fog_far,fog_max)
                 VALUES(77,92,0,31,52,46,100.0,4000.0,1.0);
                 INSERT INTO lighting_templates(id,fog_near_r,fog_near_g,fog_near_b,fog_near,fog_far)
                 VALUES(88,7,8,9,200.0,3000.0);
                 INSERT INTO room_bounds(ref_id,cell_id,pos_x,pos_y,pos_z,rot_x,rot_y,rot_z,
                    half_x,half_y,half_z,lighting_template_id)
                 VALUES(99,77,1000,0,0,0,0,0,100,100,100,88);",
            )
            .unwrap();
        let mut app = App::new();
        // The room blend counts game time and takes at most 1/6 s of a frame, so a room crossing
        // below runs the frames its three seconds need.
        app.add_plugins(bevy::time::TimePlugin)
            .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_secs(4),
            ))
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<SkyMaterial>>()
            .init_resource::<SkyPalette>()
            .init_resource::<CameraSpace>()
            .init_resource::<crate::underwater::UnderwaterState>()
            .insert_resource(EnvironmentCatalog::from_connection(&connection))
            .init_resource::<ActiveSpace>();
        app.add_plugins(InteriorEnvironmentPlugin).add_systems(
            PostUpdate,
            sky_systems().before(TransformSystems::Propagate),
        );
        let camera = app
            .world_mut()
            .spawn((FogCamera, StreamingCamera, Transform::default()))
            .id();
        app.update();
        let linear = |app: &App| match app
            .world()
            .get::<DistanceFog>(camera)
            .map(|f| (f.color, &f.falloff))
        {
            Some((color, FogFalloff::Linear { start, end })) => Some((color, *start, *end)),
            _ => None,
        };
        assert_eq!(
            linear(&app),
            None,
            "the exterior has the weather's power ramp"
        );
        let exterior = app.world().get::<DistanceFog>(camera).unwrap();
        let FogFalloff::PowerRamp {
            start, end, power, ..
        } = exterior.falloff
        else {
            panic!("expected the power ramp, got {:?}", exterior.falloff);
        };
        assert_eq!(
            (start, end),
            (0.0, 80_000.0),
            "SkyrimClear's day near and far"
        );
        assert!((power - 0.4).abs() < 1e-6);
        // Door crossing, as `door_crossing::switch_space` writes it.
        app.world_mut().resource_mut::<ActiveSpace>().interior = Some(77);
        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Interior;
        app.update();
        assert_eq!(
            linear(&app),
            Some((Color::srgb_u8(31, 52, 46), 100.0, 4000.0)),
            "cell fog in the crossing frame"
        );
        // Room crossing: the camera enters room 99 (Creation x 1000, engine x 1000).
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation = Vec3::new(1000.0, 0.0, 0.0);
        // A room change blends over 3 s of game time (RF-LIGHT-CPU-024), at most 1/6 s a frame.
        for _ in 0..25 {
            app.update();
        }
        assert_eq!(
            linear(&app),
            // The room template supplies the fog distances too (RF-LIGHT-CPU-023).
            Some((Color::srgb_u8(7, 8, 9), 200.0, 3000.0)),
            "room fog colour and distances after the blend"
        );
    }

    fn only_dome(app: &mut App) -> (Entity, SkyDome, Transform, Visibility) {
        let mut domes = app
            .world_mut()
            .query::<(Entity, &SkyDome, &Transform, &Visibility)>();
        let found: Vec<_> = domes
            .iter(app.world())
            .map(|(entity, dome, transform, visibility)| (entity, *dome, *transform, *visibility))
            .collect();
        assert_eq!(found.len(), 1, "expected one sky dome");
        found[0]
    }

    #[test]
    fn dome_follows_the_camera_position_but_not_its_rotation() {
        let mut app = sky_app();
        let camera = app
            .world_mut()
            .spawn((
                Camera::default(),
                Transform::from_xyz(100.0, 250.0, -40.0)
                    .looking_to(Vec3::new(1.0, -0.4, 0.3), Vec3::Y),
                SkyCamera,
            ))
            .id();
        app.update();
        let (_, dome, transform, _) = only_dome(&mut app);
        assert_eq!(dome.camera, camera);
        assert_eq!(transform.translation, Vec3::new(100.0, 250.0, -40.0));
        assert_eq!(transform.rotation, Quat::IDENTITY);

        {
            let mut camera_transform = app.world_mut().get_mut::<Transform>(camera).unwrap();
            camera_transform.translation = Vec3::new(-8_000.0, 1_200.0, 4_096.0);
            camera_transform.rotation = Quat::from_rotation_y(2.0);
        }
        app.update();
        let (_, _, transform, _) = only_dome(&mut app);
        assert_eq!(transform.translation, Vec3::new(-8_000.0, 1_200.0, 4_096.0));
        assert_eq!(transform.rotation, Quat::IDENTITY);
    }

    #[test]
    fn cameras_without_the_marker_get_no_dome() {
        let mut app = sky_app();
        app.world_mut()
            .spawn((Camera::default(), Transform::default()));
        app.update();
        let mut domes = app.world_mut().query::<&SkyDome>();
        assert_eq!(domes.iter(app.world()).count(), 0);
    }

    #[test]
    fn dome_is_removed_with_its_camera() {
        let mut app = sky_app();
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), SkyCamera))
            .id();
        app.update();
        only_dome(&mut app);
        app.world_mut().despawn(camera);
        app.update();
        let mut domes = app.world_mut().query::<&SkyDome>();
        assert_eq!(domes.iter(app.world()).count(), 0);
    }

    #[test]
    fn interior_hides_the_dome_and_clears_to_black() {
        let mut app = sky_app();
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), SkyCamera))
            .id();
        app.update();
        let clear = |app: &App| match app.world().get::<Camera>(camera).unwrap().clear_color {
            ClearColorConfig::Custom(colour) => colour,
            other => panic!("sky camera clear colour is {other:?}"),
        };
        let (_, _, _, visibility) = only_dome(&mut app);
        assert_eq!(visibility, Visibility::Inherited);
        assert_eq!(
            clear(&app),
            SkyPalette::SKYRIM_CLEAR_DAY.clear_colour(CameraSpace::Exterior)
        );

        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Interior;
        app.update();
        let (_, _, _, visibility) = only_dome(&mut app);
        assert_eq!(visibility, Visibility::Hidden);
        assert_eq!(clear(&app), Color::BLACK);

        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Exterior;
        app.update();
        let (_, _, _, visibility) = only_dome(&mut app);
        assert_eq!(visibility, Visibility::Inherited);
    }

    #[test]
    fn palette_changes_reach_the_dome_material() {
        let mut app = sky_app();
        app.world_mut()
            .spawn((Camera::default(), Transform::default(), SkyCamera));
        app.update();
        let dimmer = SkyPalette {
            brightness: 0.25,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        *app.world_mut().resource_mut::<SkyPalette>() = dimmer;
        app.update();
        let (entity, ..) = only_dome(&mut app);
        let handle = app
            .world()
            .get::<MeshMaterial3d<SkyMaterial>>(entity)
            .unwrap()
            .0
            .clone();
        let materials = app.world().resource::<Assets<SkyMaterial>>();
        assert_eq!(
            materials.get(&handle).unwrap().sky,
            SkyUniform::new(&dimmer)
        );
    }

    /// `SkyrimClear`'s day ambient, read from the record: its mean in linear light, about
    /// (0.186, 0.324, 0.377), and its sky-facing face the brightest of the six.
    #[test]
    fn clear_day_ambient_is_the_mean_of_the_records_six_faces() {
        let lighting = WeatherLighting::SKYRIM_CLEAR_DAY;
        let mean = lighting.mean_ambient().to_linear();
        for (channel, expected) in [(mean.red, 0.186), (mean.green, 0.324), (mean.blue, 0.377)] {
            assert!(
                (channel - expected).abs() < 0.005,
                "mean ambient channel {channel}, expected about {expected}"
            );
        }
        let up = lighting.ambient_toward(Vec3::Y);
        let down = lighting.ambient_toward(Vec3::NEG_Y);
        assert!(
            up.green > down.green * 1.5,
            "an upward normal reads the sky-facing face: up {up:?}, down {down:?}"
        );
    }

    /// The sunlight is the record's warm white, not pure white: it is what tints sunlit surfaces.
    #[test]
    fn clear_day_sunlight_is_the_records_warm_white() {
        let sun = WeatherLighting::default().sunlight.to_srgba();
        assert_eq!(
            [sun.red, sun.green, sun.blue].map(|c| (c * 255.0).round() as u8),
            [190, 181, 171]
        );
    }

    /// The fog is the weather's power ramp: near, far and power from the record, the cap from its
    /// `Max` in the colour's alpha, and the near colour from the palette.
    #[test]
    fn fog_is_the_weathers_power_ramp_in_its_two_colours() {
        let palette = SkyPalette {
            fog_ramp: Some(FogRamp {
                near: 1_000.0,
                far: 81_000.0,
                power: 0.4,
                max: 0.5,
            }),
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        let fog = fog_for(&palette).expect("a complete ramp draws fog");
        assert_eq!(fog.color.alpha(), 0.5, "the colour's alpha is the cap");
        assert_eq!(
            fog.color.with_alpha(1.0),
            palette.clear_colour(CameraSpace::Exterior),
            "the far colour is Fog Far, as the sky clears to it"
        );
        let FogFalloff::PowerRamp {
            start,
            end,
            power,
            near_color,
        } = fog.falloff
        else {
            panic!("expected a power ramp, got {:?}", fog.falloff);
        };
        assert_eq!((start, end, power), (1_000.0, 81_000.0, 0.4));
        assert_eq!(near_color, palette.fog_near_colour());
        // Retail's amount at a distance: min(saturate((d - near) / (far - near))^power, max).
        let amount = |distance: f32| {
            ((distance - start) / (end - start))
                .clamp(0.0, 1.0)
                .powf(power)
                .min(fog.color.alpha())
        };
        assert_eq!(amount(500.0), 0.0);
        assert!((amount(1_000.0 + 80_000.0 * 0.1) - 0.1_f32.powf(0.4)).abs() < 1.0e-6);
        assert!(
            (amount(1_000.0 + 80_000.0 * 0.5) - 0.5).abs() < 1.0e-6,
            "capped at Max"
        );
        assert!((amount(500_000.0) - 0.5).abs() < 1.0e-6, "capped at Max");
        // Power 1 is the linear ramp.
        let linear = SkyPalette {
            fog_ramp: Some(FogRamp {
                power: 1.0,
                max: 1.0,
                ..palette.fog_ramp.unwrap()
            }),
            ..palette
        };
        let FogFalloff::PowerRamp { power, .. } = fog_for(&linear).unwrap().falloff else {
            panic!("expected a power ramp");
        };
        assert_eq!(power, 1.0);
    }

    /// A palette without a ramp (the record omitted a fog field), or with an empty one, draws no
    /// fog. No distance is invented.
    #[test]
    fn no_ramp_or_an_empty_ramp_draws_no_fog() {
        let with = |fog_ramp| SkyPalette {
            fog_ramp,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        let ramp = |near, far, max| {
            Some(FogRamp {
                near,
                far,
                power: 0.4,
                max,
            })
        };
        assert!(fog_for(&with(None)).is_none());
        assert!(fog_for(&with(ramp(100.0, 100.0, 0.85))).is_none());
        assert!(fog_for(&with(ramp(200.0, 100.0, 0.85))).is_none());
        assert!(fog_for(&with(ramp(0.0, 100.0, 0.0))).is_none());
        assert!(fog_for(&with(ramp(0.0, f32::NAN, 0.85))).is_none());
        // A power that is not positive and finite has no unverified retail meaning: no fog.
        for power in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let bad = Some(FogRamp {
                near: 0.0,
                far: 100.0,
                power,
                max: 0.85,
            });
            assert!(fog_for(&with(bad)).is_none(), "power {power}");
        }
        assert!(fog_for(&with(ramp(0.0, 100.0, 0.85))).is_some());
    }

    /// The built-in `SkyrimClear` palette carries the record's day distances.
    #[test]
    fn skyrim_clear_day_carries_the_record_fog_distances() {
        assert_eq!(
            SkyPalette::SKYRIM_CLEAR_DAY.fog_ramp,
            Some(FogRamp {
                near: 0.0,
                far: 80_000.0,
                power: 0.4,
                max: 0.85
            })
        );
    }

    /// The `skyrim` profile draws the weather's ramp and no sun glow, because the glow is a Mudcrab look.
    #[test]
    fn the_retail_look_has_no_sun_glow_and_the_mudcrab_look_does() {
        let palette = SkyPalette::SKYRIM_CLEAR_DAY;
        let mudcrab = exterior_fog(&palette, 1.0, FogLook::Mudcrab).unwrap();
        let retail = exterior_fog(&palette, 1.0, FogLook::Retail).unwrap();
        assert_eq!(mudcrab.directional_light_color, FOG_DIRECTIONAL_LIGHT_COLOR);
        assert_eq!(
            mudcrab.directional_light_exponent,
            FOG_DIRECTIONAL_LIGHT_EXPONENT
        );
        assert_eq!(retail.directional_light_color, Color::NONE);
        // The ramp is the same; the colours are the record's bytes / 255, with no sRGB decode.
        let far = crate::retail_lighting::raw_colour(palette.fog_far).to_linear();
        assert_eq!(retail.color.to_linear().red, far.red);
        assert_ne!(retail.color, mudcrab.color);
        assert!(same_falloff(&retail, &mudcrab));
    }

    fn same_falloff(a: &DistanceFog, b: &DistanceFog) -> bool {
        matches!(
            (&a.falloff, &b.falloff),
            (
                FogFalloff::PowerRamp { start: a0, end: a1, power: a2, .. }
                    | FogFalloff::PowerRampBlended { start: a0, end: a1, power: a2, .. },
                FogFalloff::PowerRamp { start: b0, end: b1, power: b2, .. }
                    | FogFalloff::PowerRampBlended { start: b0, end: b1, power: b2, .. },
            ) if a0 == b0 && a1 == b1 && a2 == b2
        )
    }

    #[test]
    fn fog_cameras_get_the_weathers_fog_and_lose_it_inside() {
        let mut app = sky_app();
        let palette = SkyPalette::SKYRIM_CLEAR_DAY;
        let unfogged = app
            .world_mut()
            .spawn((Camera::default(), Transform::default()))
            .id();
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        app.update();

        let fog = app
            .world()
            .get::<DistanceFog>(camera)
            .cloned()
            .expect("a fog camera carries fog outside");
        assert_eq!(
            fog.color.with_alpha(1.0),
            palette.clear_colour(CameraSpace::Exterior),
            "the fog colour is the colour the sky clears to"
        );
        assert_eq!(
            fog.color.alpha(),
            0.85,
            "the fog cap is the weather's Max, so distant terrain reaches the fog colour only at the cap"
        );
        assert_eq!(fog.directional_light_color, FOG_DIRECTIONAL_LIGHT_COLOR);
        assert_eq!(
            fog.directional_light_exponent,
            FOG_DIRECTIONAL_LIGHT_EXPONENT
        );
        // `SkyrimClear` by day: near 0, far 80,000, power 0.4, max 0.85.
        match &fog.falloff {
            FogFalloff::PowerRamp {
                start, end, power, ..
            } => {
                assert_eq!((*start, *end), (0.0, 80_000.0));
                assert!((*power - 0.4).abs() < 1e-6);
            }
            other => panic!("expected a power ramp, got {other:?}"),
        }
        assert!(app.world().get::<DistanceFog>(unfogged).is_none());

        // The `cool-gray` look keeps the weather's ramp and divides both distances by its
        // density scale 0.25 (Mudcrab uses its approved look): four times as far.
        *app.world_mut().resource_mut::<SkyPalette>() =
            crate::color_pipeline::SceneVisualPreset::CoolGray.sky_palette();
        app.update();
        let lighter = app.world().get::<DistanceFog>(camera).unwrap();
        assert_eq!(
            lighter.color.with_alpha(1.0),
            Color::srgb_u8(210, 222, 235).to_linear().into()
        );
        match (&fog.falloff, &lighter.falloff) {
            (
                FogFalloff::PowerRamp {
                    start, end, power, ..
                },
                FogFalloff::PowerRamp {
                    start: lighter_start,
                    end: lighter_end,
                    power: lighter_power,
                    ..
                },
            ) => {
                assert_eq!(*lighter_start, *start * 4.0);
                assert_eq!(*lighter_end, *end * 4.0);
                assert_eq!(
                    lighter_power, power,
                    "the density scale does not touch power"
                );
            }
            _ => panic!("preset fog must remain a power ramp"),
        }
        assert!(app.world().get::<DistanceFog>(unfogged).is_none());
        *app.world_mut().resource_mut::<SkyPalette>() = palette;
        app.update();
        assert!(same_fog(
            app.world().get::<DistanceFog>(camera).unwrap(),
            &fog
        ));

        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Interior;
        app.update();
        assert!(app.world().get::<DistanceFog>(camera).is_none());

        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Exterior;
        app.update();
        assert!(app.world().get::<DistanceFog>(camera).is_some());
    }

    /// The `skyrim` profile gets the weather's ramp without the sun glow, because the glow is a Mudcrab look.
    #[test]
    fn the_skyrim_profile_fog_has_no_sun_glow() {
        let mut app = sky_app();
        app.insert_resource(crate::visual_profile::VisualProfile::Skyrim);
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        app.update();
        let fog = app.world().get::<DistanceFog>(camera).unwrap();
        assert_eq!(fog.directional_light_color, Color::NONE);
        assert!(same_falloff(
            fog,
            &exterior_fog(&SkyPalette::SKYRIM_CLEAR_DAY, 1.0, FogLook::Retail).unwrap()
        ));
    }

    fn skyrim_fog_app(profile: crate::visual_profile::VisualProfile) -> (App, Entity) {
        let mut app = sky_app();
        app.insert_resource(profile);
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        (app, camera)
    }

    /// Profile gating (#891): only `skyrim` gets the full-screen composite, and its camera fog
    /// is the mode that skips the opaque draws the composite covers. `mudcrab` keeps Bevy's fog
    /// for every draw, with no composite.
    #[test]
    fn only_the_skyrim_profile_gets_the_opaque_fog_composite() {
        use crate::retail_fog::RetailFogPass;
        use crate::visual_profile::VisualProfile;
        let (mut app, camera) = skyrim_fog_app(VisualProfile::Mudcrab);
        app.update();
        assert!(app.world().get::<RetailFogPass>(camera).is_none());
        assert!(matches!(
            app.world().get::<DistanceFog>(camera).unwrap().falloff,
            FogFalloff::PowerRamp { .. }
        ));

        let (mut app, camera) = skyrim_fog_app(VisualProfile::Skyrim);
        app.update();
        assert!(matches!(
            app.world().get::<DistanceFog>(camera).unwrap().falloff,
            FogFalloff::PowerRampBlended { .. }
        ));
        let pass = app.world().get::<RetailFogPass>(camera).unwrap();
        // `SkyrimClear` by day: near 0, far 80,000, power 0.4, max 0.85.
        assert_eq!((pass.near(), pass.far()), (0.0, 80_000.0));
        assert!((pass.power() - 0.4).abs() < 1e-6);
        assert_eq!(pass.max(), 0.85);
        assert_eq!(
            pass.output_scale(),
            crate::output_scale::framebuffer_output_scale(true)
        );

        // No resource (a fixture without a profile) is the `mudcrab` look.
        let mut app = sky_app();
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        app.update();
        assert!(app.world().get::<RetailFogPass>(camera).is_none());
    }

    #[test]
    fn skyrim_selects_the_composite_from_sao_and_fog_settings() {
        use crate::retail_fog::RetailFogPass;
        let (mut app, camera) = skyrim_fog_app(crate::visual_profile::VisualProfile::Skyrim);
        for (sao, fog) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut config = crate::config::EngineConfig::default();
            config.retail_hdr.sao_enabled = sao;
            config.retail_hdr.sao_apply_fog = fog;
            app.insert_resource(config);
            app.update();
            let pass = app.world().get::<RetailFogPass>(camera);
            if fog {
                assert_eq!(pass.expect("fog composite").far(), 80_000.0);
            } else {
                assert_eq!(pass, sao.then_some(&RetailFogPass::without_fog()));
            }
        }
    }

    /// The pass follows the same gates as the camera fog: interiors, the fog setting and water.
    #[test]
    fn the_composite_is_removed_inside_with_fog_off_and_under_water() {
        use crate::retail_fog::RetailFogPass;
        let (mut app, camera) = skyrim_fog_app(crate::visual_profile::VisualProfile::Skyrim);
        app.insert_resource(crate::settings::RenderingSettings::default());
        app.update();
        assert!(app.world().get::<RetailFogPass>(camera).is_some());

        // An interior composites too. Without an interior fog property it takes the no-fog
        // record.
        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Interior;
        app.update();
        assert_eq!(
            app.world().get::<RetailFogPass>(camera),
            Some(&RetailFogPass::without_fog())
        );
        assert!(app.world().get::<DistanceFog>(camera).is_none());
        // With the cell's property it takes the same ramp and composite as an exterior.
        let params = crate::retail_fog::RetailFogParams {
            near: 100.0,
            far: 5_000.0,
            power: 1.0,
            max: 0.9,
            near_rgb: [0.1, 0.2, 0.3],
            far_rgb: [0.4, 0.5, 0.6],
        };
        app.insert_resource(crate::world::environment::interior::InteriorRetailFog(
            Some(params),
        ));
        app.update();
        assert_eq!(
            app.world().get::<RetailFogPass>(camera),
            Some(&RetailFogPass::new(params))
        );
        assert!(matches!(
            app.world().get::<DistanceFog>(camera).unwrap().falloff,
            FogFalloff::PowerRampBlended { .. }
        ));
        *app.world_mut().resource_mut::<CameraSpace>() = CameraSpace::Exterior;
        app.update();
        assert!(app.world().get::<RetailFogPass>(camera).is_some());

        // The fog toggle selects the no-fog record: retail still composites.
        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog = false;
        app.update();
        assert_eq!(
            app.world().get::<RetailFogPass>(camera),
            Some(&RetailFogPass::without_fog())
        );
        assert!(app.world().get::<DistanceFog>(camera).is_none());
    }

    /// The pass takes the weather's fields and colours as the palette blends them, the density
    /// scales divide the distances, and the colours are the near and far fog colours.
    #[test]
    fn the_composite_takes_the_weather_fields() {
        use crate::retail_fog::RetailFogPass;
        let (mut app, camera) = skyrim_fog_app(crate::visual_profile::VisualProfile::Skyrim);
        let palette = SkyPalette {
            fog_ramp: Some(FogRamp {
                near: 100.0,
                far: 900.0,
                power: 0.5,
                max: 0.6,
            }),
            fog_density_scale: 2.0,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        *app.world_mut().resource_mut::<SkyPalette>() = palette;
        app.update();
        let pass = app.world().get::<RetailFogPass>(camera).unwrap();
        assert_eq!((pass.near(), pass.far()), (50.0, 450.0));
        assert_eq!((pass.power(), pass.max()), (0.5, 0.6));
        let near = crate::retail_lighting::raw_colour(palette.fog_near).to_linear();
        let far = crate::retail_lighting::raw_colour(palette.fog_far).to_linear();
        assert_eq!(pass.near_rgb(), [near.red, near.green, near.blue]);
        assert_eq!(pass.far_rgb(), [far.red, far.green, far.blue]);
        // It is the same ramp the camera fog holds for the blended draws.
        let fog = app.world().get::<DistanceFog>(camera).unwrap();
        assert!(matches!(
            fog.falloff,
            FogFalloff::PowerRampBlended { start, end, power, .. }
                if start == 50.0 && end == 450.0 && power == 0.5
        ));
    }

    /// A record that omitted a fog field has no fog property: the no-fog composite, with no `k`
    /// scale, and nothing is invented. A record whose ramp draws nothing keeps the composite with
    /// `Fc = 0` (retail's fallback for far equal to near), so `k` still applies.
    #[test]
    fn a_missing_fog_field_takes_the_no_fog_record_and_an_empty_ramp_keeps_k() {
        use crate::retail_fog::RetailFogPass;
        let (mut app, camera) = skyrim_fog_app(crate::visual_profile::VisualProfile::Skyrim);
        *app.world_mut().resource_mut::<SkyPalette>() = SkyPalette {
            fog_ramp: None,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        app.update();
        assert_eq!(
            app.world().get::<RetailFogPass>(camera),
            Some(&RetailFogPass::without_fog())
        );
        assert!(app.world().get::<DistanceFog>(camera).is_none());

        *app.world_mut().resource_mut::<SkyPalette>() = SkyPalette {
            fog_ramp: Some(FogRamp {
                near: 500.0,
                far: 500.0,
                power: 1.0,
                max: 0.85,
            }),
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        app.update();
        let pass = app.world().get::<RetailFogPass>(camera).unwrap();
        assert_eq!(pass.max(), 0.0);
        assert_eq!(
            pass.output_scale(),
            crate::output_scale::framebuffer_output_scale(true)
        );
        assert!(app.world().get::<DistanceFog>(camera).is_none());
    }

    /// A palette with no ramp (a record that omitted a fog field) leaves the camera unfogged.
    #[test]
    fn a_palette_without_a_ramp_leaves_the_exterior_unfogged() {
        let mut app = sky_app();
        *app.world_mut().resource_mut::<SkyPalette>() = SkyPalette {
            fog_ramp: None,
            ..SkyPalette::SKYRIM_CLEAR_DAY
        };
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        app.update();
        assert!(app.world().get::<DistanceFog>(camera).is_none());
    }

    #[test]
    fn fog_density_multiplier_composes_with_palette_and_updates_live() {
        let mut app = sky_app();
        let palette = crate::color_pipeline::SceneVisualPreset::CoolGray.sky_palette();
        *app.world_mut().resource_mut::<SkyPalette>() = palette;
        app.insert_resource(crate::settings::RenderingSettings::default());
        let camera = app
            .world_mut()
            .spawn((Camera::default(), Transform::default(), FogCamera))
            .id();
        app.update();

        let authored = fog_for(&palette).unwrap();
        let current = app.world().get::<DistanceFog>(camera).unwrap();
        assert!(same_fog(current, &authored));

        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog_density_scale = 0.5;
        app.update();
        let half = app.world().get::<DistanceFog>(camera).unwrap().clone();
        assert_fog_density_factor(&half, &authored, 0.5);

        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog_density_scale = 2.0;
        app.update();
        let double = app.world().get::<DistanceFog>(camera).unwrap().clone();
        assert_fog_density_factor(&double, &authored, 2.0);

        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog_density_scale = 0.5;
        app.update();
        assert!(same_fog(
            app.world().get::<DistanceFog>(camera).unwrap(),
            &half
        ));

        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog = false;
        app.update();
        assert!(app.world().get::<DistanceFog>(camera).is_none());
        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog = true;
        app.update();
        assert!(same_fog(
            app.world().get::<DistanceFog>(camera).unwrap(),
            &half
        ));

        app.world_mut()
            .resource_mut::<crate::settings::RenderingSettings>()
            .fog_density_scale = 0.0;
        app.update();
        let zero = app.world().get::<DistanceFog>(camera).unwrap();
        let FogFalloff::PowerRamp { start, end, .. } = &zero.falloff else {
            panic!("expected a power ramp");
        };
        assert!(start.is_finite() && end.is_finite());
    }

    /// A density factor divides both distances, so a larger factor draws a denser fog.
    fn assert_fog_density_factor(actual: &DistanceFog, authored: &DistanceFog, factor: f32) {
        assert_eq!(actual.color, authored.color);
        let (
            FogFalloff::PowerRamp {
                start: authored_start,
                end: authored_end,
                ..
            },
            FogFalloff::PowerRamp {
                start: actual_start,
                end: actual_end,
                ..
            },
        ) = (&authored.falloff, &actual.falloff)
        else {
            panic!("expected a power ramp");
        };
        assert!((*actual_start - *authored_start / factor).abs() < 1.0e-1);
        assert!((*actual_end - *authored_end / factor).abs() < 1.0);
    }

    /// The palette follows the game clock: the same weather at another hour draws another fog
    /// distance, and a frozen clock leaves the palette's change tick quiet.
    #[test]
    fn the_palette_follows_the_clock_through_the_weather() {
        use crate::color_pipeline::{SceneGradeSource, SceneVisualPreset};
        use crate::weather_sky::WeatherSky;
        use crate::world::environment::{TimeOfDay, Weather, WeatherFog};
        let mut weather = Weather {
            fog: WeatherFog {
                day_near: Some(0.0),
                day_far: Some(80_000.0),
                night_near: Some(0.0),
                night_far: Some(40_000.0),
                day_power: Some(0.4),
                night_power: Some(0.4),
                day_max: Some(0.85),
                night_max: Some(0.85),
            },
            ..Default::default()
        };
        for time in TimeOfDay::ALL {
            for name in ["sky_upper", "sky_lower", "horizon", "fog_near", "fog_far"] {
                weather
                    .colors
                    .insert((name.to_owned(), time), [90, 100, 110]);
            }
        }
        let timing = crate::sun::SunTiming([33, 60, 96, 123]);
        let source = SceneGradeSource::default().with_weather(
            crate::visual_profile::VisualProfile::Skyrim,
            Some(WeatherSky::from_weather(0x81A, &weather, timing).unwrap()),
        );
        let mut app = App::new();
        app.insert_resource(source)
            .insert_resource(SceneVisualPreset::Vivid)
            .insert_resource(crate::sun::GameClock {
                hour: 12.0,
                timescale: 0.0,
            })
            .init_resource::<SkyPalette>()
            .add_systems(Update, drive_sky_palette);
        app.update();
        assert_eq!(
            app.world().resource::<SkyPalette>().fog_ramp.unwrap().far,
            80_000.0
        );
        app.update();
        assert!(
            !app.world().resource_ref::<SkyPalette>().is_changed(),
            "a frozen clock leaves the palette alone"
        );
        app.world_mut().resource_mut::<crate::sun::GameClock>().hour = 0.0;
        app.update();
        assert_eq!(
            app.world().resource::<SkyPalette>().fog_ramp.unwrap().far,
            40_000.0,
            "at midnight the night distances apply"
        );
    }

    #[test]
    fn fog_follows_the_sky_brightness_scale_so_it_matches_the_clear_colour() {
        let mut app = sky_app();
        app.insert_resource(crate::settings::RenderingSettings {
            sky_brightness_scale: 2.0,
            ..default()
        });
        let sky = app
            .world_mut()
            .spawn((
                Camera::default(),
                Transform::default(),
                SkyCamera,
                FogCamera,
            ))
            .id();
        app.update();

        let ClearColorConfig::Custom(clear) = app.world().get::<Camera>(sky).unwrap().clear_color
        else {
            panic!("the sky camera clears to a custom colour");
        };
        let fog = app.world().get::<DistanceFog>(sky).expect("fog outside");
        assert_eq!(fog.color.with_alpha(1.0), clear);
        assert_ne!(
            clear,
            SkyPalette::SKYRIM_CLEAR_DAY.clear_colour(CameraSpace::Exterior),
            "the multiplier must change the clear colour for this test to mean anything"
        );
    }

    fn lighting_app(profile: crate::visual_profile::VisualProfile, hour: f64) -> (App, Entity) {
        let mut app = App::new();
        app.insert_resource(lit_test_source(profile))
            .insert_resource(crate::sun::GameClock {
                hour,
                timescale: 0.0,
            })
            .insert_resource(GlobalAmbientLight {
                color: WeatherLighting::default().mean_ambient(),
                brightness: crate::lights::AMBIENT_ILLUMINANCE,
                ..default()
            })
            .init_resource::<DirectionalAmbientCube>()
            .add_systems(Update, drive_exterior_lighting);
        let sun = app
            .world_mut()
            .spawn((
                DirectionalLight {
                    color: WeatherLighting::default().sunlight,
                    illuminance: crate::lights::SUN_ILLUMINANCE,
                    ..default()
                },
                crate::world::environment::interior::WorldSun,
            ))
            .id();
        (app, sun)
    }

    /// The `skyrim` profile drives the sun and the ambient from the record by hour, in retail
    /// units ([near-lighting.md](../../../docs/specs/engine/near-lighting.md)): the record bytes / 255, the image space's `SunlightScale` and an ambient brightness
    /// of 1. Night is the night slot, not a factor (#653).
    #[test]
    fn the_skyrim_profile_lights_the_exterior_from_the_weather_by_hour() {
        use crate::retail_lighting::{raw_bytes, sun_illuminance};
        use crate::visual_profile::VisualProfile;
        let (mut app, sun) = lighting_app(VisualProfile::Skyrim, 12.0);
        let mut image_space = crate::retail_hdr::RetailImageSpace::default();
        image_space.block.sunlight_scale = 2.5;
        app.insert_resource(image_space);
        app.update();
        let light = app.world().get::<DirectionalLight>(sun).unwrap();
        assert_eq!(light.color, raw_bytes([200, 190, 180]));
        assert_eq!(light.illuminance, sun_illuminance(2.5));
        let day_ambient = app.world().resource::<GlobalAmbientLight>().color;
        let mean = day_ambient.to_linear();
        assert!((mean.red - 120.0 / 255.0).abs() < EPSILON);
        assert_eq!(app.world().resource::<GlobalAmbientLight>().brightness, 1.0);
        // A frozen clock leaves both change ticks quiet.
        app.update();
        assert!(
            !app.world()
                .resource_ref::<GlobalAmbientLight>()
                .is_changed()
        );
        assert!(
            !app.world()
                .entity(sun)
                .get_ref::<DirectionalLight>()
                .unwrap()
                .is_changed()
        );
        // Midnight: the night slot, much darker, with the same scale and brightness.
        app.world_mut().resource_mut::<crate::sun::GameClock>().hour = 0.0;
        app.update();
        let light = app.world().get::<DirectionalLight>(sun).unwrap();
        assert_eq!(light.color, raw_bytes([10, 20, 40]));
        assert_eq!(light.illuminance, sun_illuminance(2.5));
        let night_ambient = app.world().resource::<GlobalAmbientLight>().color;
        assert!(night_ambient.to_linear().green < day_ambient.to_linear().green * 0.5);
        // Sunset midpoint: the sunset slot.
        app.world_mut().resource_mut::<crate::sun::GameClock>().hour = 18.5;
        app.update();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            raw_bytes([180, 120, 90])
        );
    }

    /// `mudcrab` keeps its fixed look, and a run without a weather record keeps the built-in light.
    #[test]
    fn the_mudcrab_profile_and_a_weatherless_run_keep_the_fixed_light() {
        use crate::visual_profile::VisualProfile;
        let (mut app, sun) = lighting_app(VisualProfile::Mudcrab, 0.0);
        app.update();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            WeatherLighting::default().sunlight
        );
        assert_eq!(
            app.world().resource::<GlobalAmbientLight>().color,
            WeatherLighting::default().mean_ambient()
        );
        let (mut app, sun) = lighting_app(VisualProfile::Skyrim, 0.0);
        app.insert_resource(
            crate::color_pipeline::SceneGradeSource::default()
                .with_weather(VisualProfile::Skyrim, None),
        );
        app.update();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            WeatherLighting::default().sunlight
        );
    }

    #[test]
    fn missing_weather_omissions_are_reported_once_per_weather_and_row() {
        let mut reported = std::collections::HashSet::new();
        let omissions = vec!["sunlight (Night)".to_owned(), "DALC (Sunrise)".to_owned()];
        assert_eq!(
            unreported_weather_omissions(&mut reported, 0x81A, &omissions),
            ["sunlight (Night)", "DALC (Sunrise)"]
        );
        assert!(unreported_weather_omissions(&mut reported, 0x81A, &omissions).is_empty());
        let extra = vec!["sunlight (Night)".to_owned(), "sunlight (Day)".to_owned()];
        assert_eq!(
            unreported_weather_omissions(&mut reported, 0x81A, &extra),
            ["sunlight (Day)"]
        );
        assert_eq!(
            unreported_weather_omissions(&mut reported, 0x81B, &omissions),
            ["sunlight (Night)", "DALC (Sunrise)"]
        );
    }

    /// Under `skyrim` the exterior ambient is the whole cube, not its mean (#1010). The fixture's
    /// faces are all equal, so every slope is zero. The cube's mean is the raw bytes divided by
    /// 255, the object LOD material's rows, and not the sRGB-decoded flat colour.
    #[test]
    fn the_skyrim_profile_enables_the_directional_ambient_outside() {
        use crate::visual_profile::VisualProfile;
        let (mut app, _) = lighting_app(VisualProfile::Skyrim, 12.0);
        app.update();
        let cube = *app.world().resource::<DirectionalAmbientCube>();
        assert!(cube.enabled);
        // The day slot of the fixture is the bytes (120, 121, 122).
        assert!(
            (cube.mean - Vec3::new(120.0, 121.0, 122.0) / 255.0)
                .abs()
                .max_element()
                < EPSILON
        );
        // The flat colour, which Bevy's own shaders read, is the same raw mean.
        let flat = app
            .world()
            .resource::<GlobalAmbientLight>()
            .color
            .to_linear();
        assert!(
            (cube.mean.x - flat.red).abs() < EPSILON,
            "the flat colour is the raw mean: cube {}, flat {}",
            cube.mean.x,
            flat.red
        );
        assert_eq!(
            [cube.slope_x, cube.slope_y, cube.slope_z],
            [Vec3::ZERO; 3],
            "equal faces have no slope"
        );
        // A frozen clock leaves the resource's change tick quiet.
        app.update();
        assert!(
            !app.world()
                .resource_ref::<DirectionalAmbientCube>()
                .is_changed()
        );
        // The cube follows the hour with the same weights as the flat colour.
        app.world_mut().resource_mut::<crate::sun::GameClock>().hour = 0.0;
        app.update();
        let night = app.world().resource::<DirectionalAmbientCube>().mean;
        assert!(night.y < cube.mean.y * 0.2);
    }

    /// `mudcrab` never enables the directional ambient, so its ambient stays the flat colour. A
    /// `skyrim` run with a record that lacks the lighting keeps the flat colour too.
    #[test]
    fn the_mudcrab_profile_never_enables_the_directional_ambient() {
        use crate::visual_profile::VisualProfile;
        let (mut app, _) = lighting_app(VisualProfile::Mudcrab, 12.0);
        app.update();
        app.update();
        assert_eq!(
            *app.world().resource::<DirectionalAmbientCube>(),
            DirectionalAmbientCube::default()
        );
        assert!(!app.world().resource::<DirectionalAmbientCube>().enabled);
        let (mut app, _) = lighting_app(VisualProfile::Skyrim, 12.0);
        app.insert_resource(
            crate::color_pipeline::SceneGradeSource::default()
                .with_weather(VisualProfile::Skyrim, None),
        );
        app.update();
        assert!(!app.world().resource::<DirectionalAmbientCube>().enabled);
    }

    /// Six faces with a different value on every face and channel, so a swapped face, axis or sign
    /// shows. Values are raw colour values (a `Color::srgb` colour is not decoded by the cube). Worked by hand:
    /// the mean is (2.5, 2.0, 3.1) / 6 = (0.416667, 0.333333, 0.516667), slope X is
    /// (face 1 - face 0) / 2 = (-0.2, 0.3, -0.3), slope Y is (face 3 - face 2) / 2 =
    /// (0.3, -0.2, -0.2) and slope Z is (face 5 - face 4) / 2 = (0.25, -0.1, 0.15).
    fn six_known_faces() -> WeatherLighting {
        let face = |r, g, b| Color::srgb(r, g, b);
        WeatherLighting {
            sunlight: Color::BLACK,
            ambient_cube: [
                face(0.6, 0.1, 0.8),
                face(0.2, 0.7, 0.2),
                face(0.3, 0.4, 0.5),
                face(0.9, 0.0, 0.1),
                face(0.0, 0.5, 0.6),
                face(0.5, 0.3, 0.9),
            ],
        }
    }

    /// The retail form `mean + N . slopes` for the six axes and two diagonals, with the colour
    /// worked by hand for each. The engine's +X is Creation +X (stored face 1 side), the engine's
    /// up (+Y) is Creation +Z (face 5 side) and the engine's -Z is Creation +Y (face 3 side).
    #[test]
    fn the_directional_ambient_reads_six_known_faces_by_normal() {
        let cube = six_known_faces().directional_ambient();
        assert!(cube.enabled);
        let cases: [(&str, Vec3, [f32; 3]); 8] = [
            ("+X", Vec3::X, [0.216_667, 0.633_333, 0.216_667]),
            ("-X", Vec3::NEG_X, [0.616_667, 0.033_333, 0.816_667]),
            ("+Y up", Vec3::Y, [0.666_667, 0.233_333, 0.666_667]),
            ("-Y down", Vec3::NEG_Y, [0.166_667, 0.433_333, 0.366_667]),
            ("-Z", Vec3::NEG_Z, [0.716_667, 0.133_333, 0.316_667]),
            ("+Z", Vec3::Z, [0.116_667, 0.533_333, 0.716_667]),
            // Creation (0.6, 0.8, 0).
            (
                "diagonal in the ground plane",
                Vec3::new(0.6, 0.0, -0.8),
                [0.536_667, 0.353_333, 0.176_667],
            ),
            // Creation (2/7, -6/7, 3/7).
            (
                "diagonal on all three axes",
                Vec3::new(2.0, 3.0, 6.0) / 7.0,
                [0.209_524, 0.547_619, 0.666_667],
            ),
        ];
        for (name, normal, expected) in cases {
            let got = cube.evaluate(normal).to_array();
            for channel in 0..3 {
                assert!(
                    (got[channel] - expected[channel]).abs() < 1.0e-5,
                    "{name}: channel {channel} is {}, expected {}",
                    got[channel],
                    expected[channel]
                );
            }
        }
        assert!(
            (cube.mean - Vec3::new(0.416_667, 0.333_333, 0.516_667))
                .abs()
                .max_element()
                < 1.0e-5
        );
    }

    /// NEEDS 41 (reviewed): the six `DALC` colours F0 to F5 in file order apply as F0 on -X, F1 on
    /// +X, F2 on -Y, F3 on +Y, F4 on -Z and F5 on +Z, in Creation axes, with `ambient = mean +
    /// N . slope` and `slope = (F+ - F-) / 2` per axis. The engine's axes are Creation's
    /// `(x, y, z) -> (x, z, -y)`: Creation +Y is the engine's -Z and Creation +Z is the engine's
    /// up. Greys F0..F5 = 0, 0.6, 0.1, 0.9, 0.2, 0.3 give mean 0.35 and slopes 0.3, 0.4, 0.05, so
    /// each reading below is worked by hand.
    #[test]
    fn the_cube_applies_f0_to_f5_on_the_axes_needs_41_names() {
        let lighting = WeatherLighting {
            sunlight: Color::BLACK,
            ambient_cube: [0.0, 0.6, 0.1, 0.9, 0.2, 0.3].map(|g| Color::srgb(g, g, g)),
        };
        let cube = lighting.directional_ambient();
        // (Creation normal, expected grey). Engine normal = (cx, cz, -cy).
        for (name, creation, expected) in [
            ("Creation +X (F1)", Vec3::X, 0.65),
            ("Creation -X (F0)", Vec3::NEG_X, 0.05),
            ("Creation +Y (F3)", Vec3::Y, 0.75),
            ("Creation -Y (F2)", Vec3::NEG_Y, -0.05),
            ("Creation +Z (F5, up)", Vec3::Z, 0.40),
            ("Creation -Z (F4, down)", Vec3::NEG_Z, 0.30),
        ] {
            let engine = Vec3::new(creation.x, creation.z, -creation.y);
            let got = cube.evaluate(engine);
            for channel in [got.x, got.y, got.z] {
                assert!(
                    (channel - expected).abs() < 1.0e-5,
                    "{name}: reads {channel}, NEEDS 41 gives {expected}"
                );
            }
        }
    }

    /// The near cube and the object LOD material read one convention: the LOD material's CPU twin
    /// is `AmbientCube::from_dalc(..).ambient_at(creation_normal)` on the record's bytes
    /// (`lod_object_material.rs`, `lod_object.wgsl`). For byte faces, with the engine normal turned
    /// into Creation axes as `(n.x, -n.z, n.y)`, the two agree for every normal, so a face order or
    /// axis change on one path fails here. NEEDS 41 (reviewed) gives the same face order and axes.
    #[test]
    fn the_near_cube_matches_the_object_lod_rows_by_normal() {
        use crate::world::environment::{DirectionalAmbient, interior::AmbientCube};
        let colors: [[u8; 3]; 6] = [
            [153, 26, 204],
            [51, 179, 51],
            [77, 102, 128],
            [230, 0, 26],
            [0, 128, 153],
            [128, 77, 230],
        ];
        let lighting = WeatherLighting {
            sunlight: Color::BLACK,
            ambient_cube: colors.map(|[r, g, b]| Color::srgb_u8(r, g, b)),
        };
        let near = lighting.directional_ambient();
        let lod = AmbientCube::from_dalc(&DirectionalAmbient {
            colors,
            ..Default::default()
        });
        for normal in [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
            Vec3::new(2.0, 3.0, 6.0) / 7.0,
            Vec3::new(-0.6, -0.48, 0.64),
        ] {
            let creation = Vec3::new(normal.x, -normal.z, normal.y);
            let expected = Vec3::from_array(lod.ambient_at(creation));
            assert!(
                (near.evaluate(normal) - expected).abs().max_element() < 1.0e-5,
                "normal {normal}: near {:?}, object LOD {expected:?}",
                near.evaluate(normal)
            );
        }
    }

    /// An active weather record without sun colours and DALC blocks writes the fixed start-up day
    /// light under `skyrim` (`STAND-IN(#1007)`), matching tree LOD rather than leaving the old
    /// light alone.
    #[test]
    fn a_record_without_sun_colours_writes_the_stand_in_day_light() {
        use crate::visual_profile::VisualProfile;
        let (mut app, sun) = lighting_app(VisualProfile::Skyrim, 0.0);
        // A record with the sky colours and no sun colour or DALC at all.
        let mut record = crate::world::environment::Weather::default();
        for time in crate::world::environment::TimeOfDay::ALL {
            for name in ["sky_upper", "sky_lower", "horizon", "fog_near", "fog_far"] {
                record.colors.insert((name.to_owned(), time), [1, 2, 3]);
            }
        }
        let timing = crate::sun::SunTiming([33, 60, 96, 123]);
        let bare = crate::weather_sky::WeatherSky::from_weather(0x81A, &record, timing).unwrap();
        assert_eq!(bare.lighting_omissions.len(), 8);
        app.insert_resource(
            crate::color_pipeline::SceneGradeSource::default()
                .with_weather(VisualProfile::Skyrim, Some(bare)),
        );
        app.update();
        let (expected_sun, expected_ambient) = WeatherLighting::default().retail_flat_colours();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            expected_sun
        );
        assert_eq!(
            app.world().resource::<GlobalAmbientLight>().color,
            expected_ambient
        );
        assert_eq!(
            *app.world().resource::<DirectionalAmbientCube>(),
            WeatherLighting::default().directional_ambient()
        );
    }

    #[test]
    fn switching_from_complete_to_incomplete_weather_resets_near_lighting_to_stand_in() {
        use crate::visual_profile::VisualProfile;

        let (mut app, sun) = lighting_app(VisualProfile::Skyrim, 12.0);
        // First frame: near objects reflect the complete fixture weather (200, 190, 180).
        app.update();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            crate::retail_lighting::raw_bytes([200, 190, 180])
        );

        // Switch to an incomplete weather lacking a lighting colour: near objects must replace
        // the previous weather's colours with the same STAND-IN(#1007) light as tree LOD.
        let mut incomplete = crate::world::environment::Weather::default();
        for time in crate::world::environment::TimeOfDay::ALL {
            for name in ["sky_upper", "sky_lower", "horizon", "fog_near", "fog_far"] {
                incomplete
                    .colors
                    .insert((name.to_owned(), time), [90, 100, 110]);
            }
        }
        let timing = crate::sun::SunTiming([33, 60, 96, 123]);
        let sky = crate::weather_sky::WeatherSky::from_weather(0x81B, &incomplete, timing).unwrap();
        app.insert_resource(
            crate::color_pipeline::SceneGradeSource::default()
                .with_weather(VisualProfile::Skyrim, Some(sky)),
        );
        app.update();

        let (fallback_sun, fallback_ambient) = WeatherLighting::default().retail_flat_colours();
        assert_eq!(
            app.world().get::<DirectionalLight>(sun).unwrap().color,
            fallback_sun
        );
        assert_eq!(
            app.world().resource::<GlobalAmbientLight>().color,
            fallback_ambient
        );
        assert_eq!(
            *app.world().resource::<DirectionalAmbientCube>(),
            WeatherLighting::default().directional_ambient()
        );

        // Subsequent updates under the incomplete weather keep change ticks quiet.
        app.update();
        assert!(
            !app.world()
                .resource_ref::<GlobalAmbientLight>()
                .is_changed()
        );
        assert!(
            !app.world()
                .entity(sun)
                .get_ref::<DirectionalLight>()
                .unwrap()
                .is_changed()
        );
    }
}
