//! Pure demand ordering. Inputs must contain only currently relevant work.
//!
//! This estimates view-facing footprint from bounds, a 6-plane camera frustum plus a peripheral
//! band, and a clamped camera-velocity lookahead anchor. Callers retain ownership of readiness,
//! cancellation, quotas and scheduling progress.

use crate::world::components::CELL_SIZE;
use bevy::math::{DVec3, Quat, Vec3};
use std::cmp::Ordering;

pub(super) const AGED_SERVICE_INTERVAL: u64 = 8;
/// Initial protection distance in runtime units: one exterior cell from the bounds surface.
pub(super) const COLLISION_PROTECTION_DISTANCE: f64 = CELL_SIZE as f64;
/// Distance ring width in runtime units so inner cells complete before far rings are prioritized.
/// Mudcrab tuning (not retail): sized to one exterior cell (`CELL_SIZE`) so the 1-cell and 2-cell
/// local neighborhoods finish without gaps even at stream radius 16.
pub(super) const DISTANCE_RING_SIZE: f64 = CELL_SIZE as f64;
/// Mudcrab tuning (not retail): angular margin outside the camera frustum planes so fast camera
/// turns find adjacent geometry warmed; set to 25 degrees (~0.436 rad) and measured on the M4 Pro
/// `travel.json` route (0 pending within 1/2 cells across 977 post-5 s frames).
pub(super) const PERIPHERAL_BAND_RADIANS: f64 = 25.0_f64 * std::f64::consts::PI / 180.0;
/// Mudcrab tuning (not retail): camera velocity lookahead horizon in seconds for prefetching ahead
/// of motion; set to 1.0 s and measured at 4,096 units/s (153 cell unloads, 0 stale responses, 0
/// pending within 1/2 cells on 1,947 of 1,952 moving frames).
pub(super) const VELOCITY_LOOKAHEAD_SECS: f64 = 1.0;
/// Mudcrab tuning (not retail): clamp lookahead offset to one exterior cell (`CELL_SIZE`) so high
/// flight speeds do not abandon the player's immediate cell.
pub(super) const MAX_LOOKAHEAD_DISTANCE: f64 = CELL_SIZE as f64;
const DEFAULT_VERTICAL_FOV_RADIANS: f64 = 60.0_f64 * std::f64::consts::PI / 180.0;
const DEFAULT_ASPECT_RATIO: f64 = 16.0 / 9.0;
const DEFAULT_NEAR_PLANE: f64 = 1.0;
const DEFAULT_FAR_PLANE: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ViewTier {
    InFrustum = 0,
    PeripheralBand = 1,
    Outside = 2,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PriorityView {
    pub position: DVec3,
    pub anchor: DVec3,
    pub forward: DVec3,
    pub right: DVec3,
    pub up: DVec3,
    pub tan_half_v: f64,
    pub tan_half_h: f64,
    pub near: f64,
    pub far: f64,
}

impl PriorityView {
    pub(super) fn invalid() -> Self {
        Self {
            position: DVec3::NAN,
            anchor: DVec3::NAN,
            forward: DVec3::NAN,
            right: DVec3::NAN,
            up: DVec3::NAN,
            tan_half_v: f64::NAN,
            tan_half_h: f64::NAN,
            near: DEFAULT_NEAR_PLANE,
            far: DEFAULT_FAR_PLANE,
        }
    }

    /// Predicted streaming anchor from camera position and world-space velocity, clamped to
    /// [`MAX_LOOKAHEAD_DISTANCE`].
    pub(super) fn predicted_anchor(position: DVec3, velocity: DVec3) -> DVec3 {
        if !position.is_finite() || !velocity.is_finite() {
            return position;
        }
        let mut offset = velocity * VELOCITY_LOOKAHEAD_SECS;
        let len = offset.length();
        if !len.is_finite() || len == 0.0 {
            return position;
        }
        if len > MAX_LOOKAHEAD_DISTANCE {
            offset *= MAX_LOOKAHEAD_DISTANCE / len;
        }
        position + offset
    }

    pub(super) fn from_camera(
        position: DVec3,
        rotation: Quat,
        velocity: DVec3,
        vertical_fov_radians: f64,
        aspect_ratio: f64,
        near: f64,
        far: f64,
    ) -> Self {
        let forward = (rotation * Vec3::NEG_Z).as_dvec3().normalize_or_zero();
        let right = (rotation * Vec3::X).as_dvec3().normalize_or_zero();
        let up = (rotation * Vec3::Y).as_dvec3().normalize_or_zero();
        let fov = if vertical_fov_radians.is_finite() && vertical_fov_radians > 0.0 {
            vertical_fov_radians.clamp(0.05, std::f64::consts::PI - 0.05)
        } else {
            DEFAULT_VERTICAL_FOV_RADIANS
        };
        let aspect = if aspect_ratio.is_finite() && aspect_ratio > 0.0 {
            aspect_ratio.clamp(0.1, 10.0)
        } else {
            DEFAULT_ASPECT_RATIO
        };
        let tan_half_v = (fov * 0.5).tan();
        let tan_half_h = tan_half_v * aspect;
        let near = if near.is_finite() && near >= 0.0 {
            near
        } else {
            DEFAULT_NEAR_PLANE
        };
        let far = if far.is_finite() && far > near {
            far
        } else {
            DEFAULT_FAR_PLANE
        };
        Self {
            position,
            anchor: Self::predicted_anchor(position, velocity),
            forward,
            right,
            up,
            tan_half_v,
            tan_half_h,
            near,
            far,
        }
    }

    #[cfg(test)]
    pub(super) fn facing(position: DVec3, forward: DVec3) -> Self {
        let dir = forward.normalize_or_zero();
        if dir == DVec3::ZERO || !dir.is_finite() {
            return Self::invalid();
        }
        let world_up = if dir.y.abs() < 0.99 {
            DVec3::Y
        } else {
            DVec3::Z
        };
        let right = dir.cross(world_up).normalize();
        let up = right.cross(dir).normalize();
        let tan_half_v = (DEFAULT_VERTICAL_FOV_RADIANS * 0.5).tan();
        Self {
            position,
            anchor: position,
            forward: dir,
            right,
            up,
            tan_half_v,
            tan_half_h: tan_half_v * DEFAULT_ASPECT_RATIO,
            near: DEFAULT_NEAR_PLANE,
            far: DEFAULT_FAR_PLANE,
        }
    }

    pub(super) fn is_valid(&self) -> bool {
        self.position.is_finite()
            && self.anchor.is_finite()
            && self.forward.is_finite()
            && self.right.is_finite()
            && self.up.is_finite()
            && self.forward.length_squared() > 0.0
            && self.right.length_squared() > 0.0
            && self.up.length_squared() > 0.0
            && self.tan_half_v.is_finite()
            && self.tan_half_v > 0.0
            && self.tan_half_h.is_finite()
            && self.tan_half_h > 0.0
            && self.near.is_finite()
            && self.far.is_finite()
    }
}

fn sphere_in_cone_frustum(
    offset: DVec3,
    radius: f64,
    half_angle_h: f64,
    half_angle_v: f64,
    near: f64,
    far: f64,
) -> bool {
    if offset.z + radius < near || offset.z - radius > far {
        return false;
    }
    let (sin_h, cos_h) = half_angle_h.sin_cos();
    if offset.x.abs() * cos_h - offset.z * sin_h > radius {
        return false;
    }
    let (sin_v, cos_v) = half_angle_v.sin_cos();
    if offset.y.abs() * cos_v - offset.z * sin_v > radius {
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DemandPriority {
    protected_collision: bool,
    coarse_terrain: bool,
    distance_band: u64,
    view_tier: ViewTier,
    projected_radius: f64,
    surface_distance: f64,
    sequence: u64,
    center: [f64; 3],
}

impl DemandPriority {
    pub(super) fn new(
        view: PriorityView,
        center: DVec3,
        bounds_radius: Option<f64>,
        collision_candidate: bool,
        sequence: u64,
    ) -> Self {
        let radius = bounds_radius
            .filter(|radius| radius.is_finite() && *radius > 0.0)
            .unwrap_or(0.0);
        let camera_offset = center - view.position;
        let camera_distance = camera_offset.length();
        let anchor_offset = center - view.anchor;
        let anchor_distance = anchor_offset.length();
        let valid = view.is_valid()
            && center.is_finite()
            && camera_distance.is_finite()
            && anchor_distance.is_finite();
        let camera_surface_distance = if valid {
            (camera_distance - radius).max(0.0)
        } else {
            f64::INFINITY
        };
        let surface_distance = if valid {
            (anchor_distance - radius).max(0.0)
        } else {
            f64::INFINITY
        };
        let distance_band = if valid {
            (surface_distance / DISTANCE_RING_SIZE).floor() as u64
        } else {
            u64::MAX
        };
        let view_tier = if !valid {
            ViewTier::Outside
        } else {
            let local_offset = DVec3::new(
                camera_offset.dot(view.right),
                camera_offset.dot(view.up),
                camera_offset.dot(view.forward),
            );
            let half_h = view.tan_half_h.atan();
            let half_v = view.tan_half_v.atan();
            if camera_distance <= radius
                || sphere_in_cone_frustum(local_offset, radius, half_h, half_v, view.near, view.far)
            {
                ViewTier::InFrustum
            } else {
                let band_h = (half_h + PERIPHERAL_BAND_RADIANS).min(std::f64::consts::PI - 0.01);
                let band_v = (half_v + PERIPHERAL_BAND_RADIANS).min(std::f64::consts::PI - 0.01);
                if sphere_in_cone_frustum(local_offset, radius, band_h, band_v, 0.0, view.far) {
                    ViewTier::PeripheralBand
                } else {
                    ViewTier::Outside
                }
            }
        };
        let projected_radius = if view_tier != ViewTier::Outside && radius > 0.0 {
            (radius / camera_distance.max(radius)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            coarse_terrain: false,
            protected_collision: valid
                && collision_candidate
                && camera_surface_distance <= COLLISION_PROTECTION_DISTANCE,
            distance_band,
            view_tier,
            projected_radius,
            surface_distance,
            sequence,
            // Nonfinite coordinates never enter total ordering as NaNs or signed infinities.
            center: center
                .to_array()
                .map(|value| if value.is_finite() { value } else { 0.0 }),
        }
    }

    /// Coarse terrain has a separate optional lane; broad chunk bounds must not displace
    /// nearby detailed placements. The aged lane still services these relevant chunks.
    pub(super) fn with_coarse_terrain(mut self, coarse: bool) -> Self {
        self.coarse_terrain = coarse;
        self
    }

    /// Less means earlier service. Sequence and coordinates make ordinary ties repeatable.
    pub(super) fn compare(&self, other: &Self) -> Ordering {
        other
            .protected_collision
            .cmp(&self.protected_collision)
            .then_with(|| self.coarse_terrain.cmp(&other.coarse_terrain))
            .then_with(|| self.distance_band.cmp(&other.distance_band))
            .then_with(|| self.view_tier.cmp(&other.view_tier))
            .then_with(|| other.projected_radius.total_cmp(&self.projected_radius))
            .then_with(|| self.surface_distance.total_cmp(&other.surface_distance))
            .then_with(|| self.compare_age(other))
    }

    #[cfg(test)]
    pub(super) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub(super) fn is_protected_collision(&self) -> bool {
        self.protected_collision
    }

    pub(super) fn compare_age(&self, other: &Self) -> Ordering {
        self.sequence
            .cmp(&other.sequence)
            .then_with(|| self.center[0].total_cmp(&other.center[0]))
            .then_with(|| self.center[1].total_cmp(&other.center[1]))
            .then_with(|| self.center[2].total_cmp(&other.center[2]))
    }
}

/// One aged choice in eight, counted by completed choices rather than frames or failed scans.
/// The aged lane may service a noncollision job; protection is priority, not readiness assurance.
/// Caller-supplied sequences must encode age and candidate order must have deterministic ties.
#[cfg(test)]
pub(super) fn choose_next(candidates: &[DemandPriority], completed_choices: u64) -> Option<usize> {
    let aged_choice = completed_choices % AGED_SERVICE_INTERVAL == AGED_SERVICE_INTERVAL - 1;
    candidates
        .iter()
        .enumerate()
        .min_by(|(left_index, left), (right_index, right)| {
            let order = if aged_choice {
                left.compare_age(right)
            } else {
                left.compare(right)
            };
            order.then_with(|| left_index.cmp(right_index))
        })
        .map(|(index, _)| index)
}

/// Batch repeated selection/removal, returning original candidate indices.
/// Two sorted orders and advancing cursors avoid rescanning the queue for every choice.
pub(super) fn ordered_choices(
    candidates: &[DemandPriority],
    completed_choices: u64,
    count: usize,
) -> Vec<usize> {
    let count = count.min(candidates.len());
    if count == 0 {
        return Vec::new();
    }
    let mut normal: Vec<_> = (0..candidates.len()).collect();
    let mut aged = normal.clone();
    normal.sort_unstable_by(|&left, &right| {
        candidates[left]
            .compare(&candidates[right])
            .then_with(|| left.cmp(&right))
    });
    aged.sort_unstable_by(|&left, &right| {
        candidates[left]
            .compare_age(&candidates[right])
            .then_with(|| left.cmp(&right))
    });
    let mut used = vec![false; candidates.len()];
    let mut normal_cursor = 0;
    let mut aged_cursor = 0;
    let mut choices = completed_choices;
    let mut selected = Vec::with_capacity(count);
    for _ in 0..count {
        let aged_choice = choices % AGED_SERVICE_INTERVAL == AGED_SERVICE_INTERVAL - 1;
        let (order, cursor) = if aged_choice {
            (&aged, &mut aged_cursor)
        } else {
            (&normal, &mut normal_cursor)
        };
        while used[order[*cursor]] {
            *cursor += 1;
        }
        let index = order[*cursor];
        *cursor += 1;
        used[index] = true;
        selected.push(index);
        choices = choices.saturating_add(1);
    }
    selected
}

/// Rank a shared scene by its best relevant placement, retaining its oldest subscriber's age.
/// Recompute after demand changes; callers still deduplicate actual asset requests.
pub(super) fn shared_scene_priority(
    subscribers: impl IntoIterator<Item = DemandPriority>,
) -> Option<DemandPriority> {
    let mut best: Option<DemandPriority> = None;
    let mut oldest = u64::MAX;
    for priority in subscribers {
        oldest = oldest.min(priority.sequence);
        if best.is_none_or(|current| priority.compare(&current).is_lt()) {
            best = Some(priority);
        }
    }
    best.map(|mut priority| {
        priority.sequence = oldest;
        priority
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> PriorityView {
        PriorityView::facing(DVec3::ZERO, DVec3::NEG_Z)
    }

    fn demand(
        center: DVec3,
        radius: Option<f64>,
        collision: bool,
        sequence: u64,
    ) -> DemandPriority {
        DemandPriority::new(view(), center, radius, collision, sequence)
    }

    #[test]
    fn nearby_collision_is_protected_behind_the_camera() {
        let collision = demand(DVec3::new(0.0, 0.0, 100.0), Some(10.0), true, 2);
        let building = demand(DVec3::new(0.0, 0.0, -100.0), Some(80.0), false, 1);
        assert!(collision.compare(&building).is_lt());
        let far_collision = demand(DVec3::new(0.0, 0.0, 9000.0), Some(10.0), true, 0);
        assert!(building.compare(&far_collision).is_lt());
    }

    #[test]
    fn building_footprint_outweighs_clutter_at_similar_distance() {
        let clutter = demand(DVec3::new(0.0, 0.0, -1000.0), Some(2.0), false, 0);
        let building = demand(DVec3::new(0.0, 0.0, -1100.0), Some(100.0), false, 1);
        assert_eq!(choose_next(&[clutter, building], 0), Some(1));
    }

    #[test]
    fn turning_reverses_view_facing_priority() {
        let centers = [DVec3::new(0.0, 0.0, -1000.0), DVec3::new(0.0, 0.0, 1000.0)];
        let priorities = centers.map(|center| demand(center, Some(20.0), false, 0));
        assert_eq!(choose_next(&priorities, 0), Some(0));
        let reversed = PriorityView::facing(DVec3::ZERO, DVec3::Z);
        let priorities =
            centers.map(|center| DemandPriority::new(reversed, center, Some(20.0), false, 0));
        assert_eq!(choose_next(&priorities, 0), Some(1));
    }

    #[test]
    fn every_eighth_completed_choice_services_old_unknown_bounds() {
        let unknown = demand(DVec3::new(0.0, 0.0, 1000.0), None, false, 1);
        let building = demand(DVec3::new(0.0, 0.0, -1000.0), Some(100.0), false, 2);
        for completed in 0..7 {
            assert_eq!(choose_next(&[building, unknown], completed), Some(0));
        }
        assert_eq!(choose_next(&[building, unknown], 7), Some(1));
        assert_eq!(choose_next(&[building, unknown], 15), Some(1));
        assert_eq!(choose_next(&[], 7), None);
    }

    #[test]
    fn invalid_inputs_fall_back_to_age_and_inside_bounds_stay_finite() {
        let invalid_view = PriorityView::invalid();
        let first = DemandPriority::new(invalid_view, DVec3::ZERO, Some(10.0), true, 1);
        let second = DemandPriority::new(invalid_view, DVec3::Z, Some(20.0), false, 2);
        assert!(first.compare(&second).is_lt());
        let inside = demand(DVec3::ZERO, Some(100.0), false, 3);
        assert_eq!(inside.projected_radius, 1.0);
        assert_eq!(inside.surface_distance, 0.0);
        assert!(inside.projected_radius.is_finite());
        let invalid_bounds = demand(DVec3::NEG_Z, Some(f64::NAN), false, 4);
        assert_eq!(invalid_bounds.projected_radius, 0.0);
    }

    #[test]
    fn ties_and_rebases_use_stable_coordinates() {
        let center = DVec3::new(-16384.0, 40.0, 8192.0);
        let camera = DVec3::new(-16000.0, 50.0, 8000.0);
        let first = DemandPriority::new(
            PriorityView::facing(camera, DVec3::NEG_Z),
            center,
            Some(20.0),
            false,
            3,
        );
        let offset = DVec3::new(-12288.0, 0.0, 8192.0);
        let rebased = DemandPriority::new(
            PriorityView::facing((camera - offset) + offset, DVec3::NEG_Z),
            (center - offset) + offset,
            Some(20.0),
            false,
            3,
        );
        assert_eq!(first.compare(&rebased), Ordering::Equal);
        let older = DemandPriority::new(
            PriorityView::facing(camera, DVec3::NEG_Z),
            center,
            Some(20.0),
            false,
            2,
        );
        assert!(older.compare(&first).is_lt());
        let left = demand(DVec3::new(-10.0, 0.0, -100.0), Some(2.0), false, 1);
        let right = demand(DVec3::new(10.0, 0.0, -100.0), Some(2.0), false, 1);
        assert!(left.compare(&right).is_lt());
    }

    #[test]
    fn shared_scene_uses_best_coverage_and_oldest_relevant_age() {
        let old_offscreen = demand(DVec3::new(0.0, 0.0, 1000.0), Some(2.0), false, 1);
        let visible = demand(DVec3::new(0.0, 0.0, -1000.0), Some(100.0), false, 8);
        let shared = shared_scene_priority([old_offscreen, visible]).unwrap();
        assert_eq!(shared.view_tier, ViewTier::InFrustum);
        assert_eq!(shared.projected_radius, visible.projected_radius);
        assert_eq!(shared.sequence(), 1);
        assert!(shared_scene_priority([]).is_none());
    }

    #[test]
    fn frustum_and_peripheral_band_rank_ahead_of_outside_in_same_ring() {
        let narrow = PriorityView::from_camera(
            DVec3::ZERO,
            Quat::IDENTITY,
            DVec3::ZERO,
            60.0_f64.to_radians(),
            1.0,
            1.0,
            50_000.0,
        );
        // 0 deg: inside 60 deg FOV (half angle 30 deg).
        let center_front =
            DemandPriority::new(narrow, DVec3::new(0.0, 0.0, -1000.0), Some(10.0), false, 3);
        // 42 deg off-axis: outside 30 deg half-angle, inside 30+25=55 deg peripheral band.
        let angle = 42.0_f64.to_radians();
        let peripheral = DemandPriority::new(
            narrow,
            DVec3::new(1000.0 * angle.sin(), 0.0, -1000.0 * angle.cos()),
            Some(10.0),
            false,
            2,
        );
        // 75 deg off-axis: outside peripheral band (and forward hemisphere would have accepted it!).
        let side = 75.0_f64.to_radians();
        let outside = DemandPriority::new(
            narrow,
            DVec3::new(1000.0 * side.sin(), 0.0, -1000.0 * side.cos()),
            Some(10.0),
            false,
            1,
        );
        assert_eq!(center_front.view_tier, ViewTier::InFrustum);
        assert_eq!(peripheral.view_tier, ViewTier::PeripheralBand);
        assert_eq!(outside.view_tier, ViewTier::Outside);
        assert!(center_front.compare(&peripheral).is_lt());
        assert!(peripheral.compare(&outside).is_lt());
    }

    #[test]
    fn near_ring_beats_far_frustum_and_velocity_lookahead_is_clamped() {
        let static_view = view();
        let near_behind = DemandPriority::new(
            static_view,
            DVec3::new(0.0, 0.0, 500.0),
            Some(10.0),
            false,
            1,
        );
        let far_front = DemandPriority::new(
            static_view,
            DVec3::new(0.0, 0.0, -30_000.0),
            Some(500.0),
            false,
            0,
        );
        assert!(near_behind.compare(&far_front).is_lt());

        let fast_view = PriorityView::from_camera(
            DVec3::ZERO,
            Quat::IDENTITY,
            DVec3::new(0.0, 0.0, -50_000.0),
            60.0_f64.to_radians(),
            16.0 / 9.0,
            1.0,
            100_000.0,
        );
        assert!((fast_view.anchor - DVec3::new(0.0, 0.0, -MAX_LOOKAHEAD_DISTANCE)).length() < 1e-6);
        let ahead = DemandPriority::new(
            fast_view,
            DVec3::new(0.0, 0.0, -MAX_LOOKAHEAD_DISTANCE),
            Some(10.0),
            false,
            1,
        );
        let behind = DemandPriority::new(
            fast_view,
            DVec3::new(0.0, 0.0, MAX_LOOKAHEAD_DISTANCE),
            Some(10.0),
            false,
            0,
        );
        assert!(ahead.compare(&behind).is_lt());
        // Collision protection remains anchored at actual camera position, not lookahead anchor.
        let near_body_collision =
            DemandPriority::new(fast_view, DVec3::new(0.0, 0.0, 200.0), Some(10.0), true, 2);
        assert!(near_body_collision.is_protected_collision());
        assert!(near_body_collision.compare(&ahead).is_lt());
    }

    #[test]
    fn nearby_detail_precedes_giant_coarse_bounds_but_aged_service_keeps_coarse_moving() {
        let coarse = demand(DVec3::new(0.0, 0.0, -32768.0), Some(46340.0), false, 1)
            .with_coarse_terrain(true);
        let building = demand(DVec3::new(0.0, 0.0, -1000.0), Some(100.0), false, 2);
        assert_eq!(coarse.projected_radius, 1.0);
        assert!(building.compare(&coarse).is_lt());
        for completed in 0..7 {
            assert_eq!(choose_next(&[coarse, building], completed), Some(1));
        }
        assert_eq!(choose_next(&[coarse, building], 7), Some(0));
        assert_eq!(choose_next(&[coarse, building], 8), Some(1));
        assert_eq!(choose_next(&[coarse], 8), Some(0));
    }

    #[test]
    fn batch_choices_match_repeated_selection_across_lanes_and_budget_boundaries() {
        let candidates = [
            demand(DVec3::new(0.0, 0.0, 100.0), Some(5.0), true, 6),
            demand(DVec3::new(0.0, 0.0, -1000.0), Some(100.0), false, 4),
            demand(DVec3::new(0.0, 0.0, -32768.0), Some(46340.0), false, 2)
                .with_coarse_terrain(true),
            demand(DVec3::new(0.0, 0.0, 1000.0), None, false, 1),
            demand(DVec3::new(0.0, 0.0, -1000.0), Some(2.0), false, 3),
            demand(DVec3::new(0.0, 0.0, -500.0), Some(40.0), true, 5),
            demand(DVec3::new(-100.0, 0.0, -1000.0), Some(20.0), false, 8),
            demand(DVec3::new(100.0, 0.0, -1000.0), Some(20.0), false, 8),
            demand(DVec3::new(100.0, 0.0, -1000.0), Some(20.0), false, 8),
        ];
        for start in (0..=16).chain([u64::MAX - 1, u64::MAX]) {
            for limit in [0, 1, 8, candidates.len(), candidates.len() + 3] {
                let mut remaining: Vec<_> = candidates.iter().copied().enumerate().collect();
                let mut expected = Vec::new();
                let mut completed = start;
                for _ in 0..limit.min(candidates.len()) {
                    let priorities: Vec<_> = remaining.iter().map(|(_, rank)| *rank).collect();
                    let next = choose_next(&priorities, completed).unwrap();
                    expected.push(remaining.remove(next).0);
                    completed = completed.saturating_add(1);
                }
                assert_eq!(
                    ordered_choices(&candidates, start, limit),
                    expected,
                    "start={start}, limit={limit}"
                );
            }
        }
        assert!(ordered_choices(&[], 7, 8).is_empty());
    }
}
