//! The 3D view: input handling, the GPU paint callback and the tools drawn
//! on top of it (section handle, measurements, floating toolbars).

use eframe::egui::{
    self, Align2, Color32, FontId, PointerButton, Pos2, Rect, RichText, Sense, Shape, Stroke, Vec2,
};
use eframe::egui_wgpu;
use egui_phosphor::regular as icon;
use glam::{Vec2 as GVec2, Vec3};

use crate::app::{OpenCheckApp, Walk};
use crate::camera::Ray;
use crate::measure::{self, MeasureKind, Measurement};
use crate::render::{CameraUniform, ViewportCallback};
use crate::scene::PickHit;
use crate::snap::{Candidates, Snap, SnapKind, ray_segment_closest};
use crate::theme;

const ORBIT_SPEED: f32 = 0.006;
const ZOOM_SPEED: f32 = 0.0018;
const LASER: Color32 = Color32::from_rgb(230, 40, 60);

pub fn show(app: &mut OpenCheckApp, ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    // Keep a strip along both sides free so the side panels can still be
    // resized: their drag handles reach a few pixels into the view.
    let response = ui.interact(
        rect.shrink2(Vec2::new(8.0, 0.0)),
        ui.id().with("viewport"),
        Sense::click_and_drag(),
    );
    let aspect = rect.width() / rect.height().max(1.0);
    app.nav.aspect = aspect;

    paint_background(ui, rect);

    if app.federation.is_empty() {
        empty_state(app, ui, rect, &response);
        return;
    }

    if app.nav.walk != Walk::Off && app.is_editing_area() {
        app.nav.walk = Walk::Off;
    }
    let placed = handle_walk(app, ui, rect, &response, aspect);
    handle_navigation(app, ui, rect, &response, aspect);
    if placed || app.nav.walk == Walk::Placing {
        // The click put the walker down; it selects nothing.
    } else if app.is_editing_area() {
        crate::area_edit::interact(app, ui, rect, &response, aspect);
    } else if app.measure.active {
        handle_measuring(app, ui, rect, &response, aspect);
    } else {
        handle_selection(app, ui, rect, &response, aspect);
    }
    handle_keyboard(app, ui, &response);

    app.camera.update_clip_planes(&app.scene_bounds);
    let uniform = CameraUniform {
        view_proj: app.camera.view_proj(aspect).to_cols_array_2d(),
        eye: app.camera.eye.extend(1.0).to_array(),
        // A horizontal cut is a box that is unbounded except at the top.
        section_point: app
            .view
            .section
            .map_or([0.0; 4], |s| s.point.extend(0.0).to_array()),
        section_normal: app
            .view
            .section
            .map_or([0.0, 0.0, 1.0, 0.0], |s| s.normal.extend(0.0).to_array()),
        params: [
            if app.view.section.is_some() { 1.0 } else { 0.0 },
            0.12,
            0.0,
            0.0,
        ],
    };
    ui.painter().add(egui_wgpu::Callback::new_paint_callback(
        rect,
        ViewportCallback { camera: uniform },
    ));

    if let (Some(pivot), true) = (app.nav.pivot, response.dragged_by(PointerButton::Primary))
        && let Some(p) = project(app, rect, aspect, pivot)
    {
        ui.painter().circle_filled(p, 4.5, theme::accent());
        ui.painter().circle_stroke(
            p,
            8.0,
            Stroke::new(1.5, theme::accent().gamma_multiply(0.5)),
        );
    }

    app.viewport_rect = rect;
    if app.is_editing_area() {
        crate::area_edit::draw(app, ui, rect, aspect);
        error_toasts(app, ui, rect);
        return;
    }
    if app.is_capturing() {
        // Pictures for exports: the model and the issue marker only; a
        // documented check also shows its levels.
        if app.check_docs.shot.is_some() {
            crate::visual_ui::draw_levels(app, ui, rect, aspect);
            crate::visual_ui::draw_marks(app, ui, rect, aspect);
            crate::visual_ui::draw_plan(app, ui, rect, aspect);
        }
        draw_focus_marker(app, ui, rect, aspect);
        capture_progress(app, ui, rect);
        return;
    }
    crate::visual_ui::draw_levels(app, ui, rect, aspect);
    crate::visual_ui::draw_marks(app, ui, rect, aspect);
    crate::visual_ui::draw_plan(app, ui, rect, aspect);
    draw_measurements(app, ui, rect, aspect);
    draw_focus_zones(app, ui, rect, aspect);
    draw_focus_marker(app, ui, rect, aspect);
    crate::markers::draw(app, ui, rect, aspect, &response);
    section_handle(app, ui, rect, aspect);
    storey_bar(app, ui, rect);
    tool_bar(app, ui, rect);
    if app.measure.active {
        measure_hint(app, ui, rect);
    } else if app.nav.walk != Walk::Off {
        walk_hint(app, ui, rect);
    }
    error_toasts(app, ui, rect);
    drop_overlay(ui, rect);
    web_busy_note(app, ui, rect);
}

/// In the browser loading and checking run on the page, which stops
/// responding meanwhile; a clear note says it is working, not stuck.
fn web_busy_note(app: &OpenCheckApp, ui: &egui::Ui, rect: Rect) {
    if !crate::platform::IS_WEB || !app.is_busy() {
        return;
    }
    let painter = ui.painter();
    let card = Rect::from_center_size(rect.center(), Vec2::new(rect.width().min(420.0), 96.0));
    painter.rect_filled(card, 8.0, theme::surface());
    painter.rect_stroke(
        card,
        8.0,
        Stroke::new(1.0, theme::border()),
        egui::StrokeKind::Inside,
    );
    painter.text(
        card.center() - Vec2::new(0.0, 14.0),
        Align2::CENTER_CENTER,
        format!("{}  {}", icon::HOURGLASS_MEDIUM, app.busy_text()),
        FontId::proportional(17.0),
        theme::text(),
    );
    painter.text(
        card.center() + Vec2::new(0.0, 16.0),
        Align2::CENTER_CENTER,
        "The page may not respond until this is done.",
        FontId::proportional(13.0),
        theme::text_muted(),
    );
}

/// A small progress note below the 3D view while pictures are taken; it is
/// outside the captured area.
fn capture_progress(app: &OpenCheckApp, ui: &egui::Ui, rect: Rect) {
    if let Some(capture) = &app.capture {
        let (done, total) = capture.progress();
        ui.ctx().debug_painter().text(
            rect.center_bottom() + Vec2::new(0.0, 14.0),
            Align2::CENTER_TOP,
            format!("Taking pictures {done}/{total}…"),
            FontId::proportional(13.0),
            theme::text_muted(),
        );
    }
}

fn paint_background(ui: &egui::Ui, rect: Rect) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), theme::SKY_TOP);
    mesh.colored_vertex(rect.right_top(), theme::SKY_TOP);
    mesh.colored_vertex(rect.right_bottom(), theme::SKY_BOTTOM);
    mesh.colored_vertex(rect.left_bottom(), theme::SKY_BOTTOM);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(Shape::mesh(mesh));
}

fn empty_state(app: &mut OpenCheckApp, ui: &mut egui::Ui, rect: Rect, response: &egui::Response) {
    let center = rect.center();
    let painter = ui.painter();
    painter.text(
        center - Vec2::new(0.0, 44.0),
        Align2::CENTER_CENTER,
        icon::FILE_ARROW_UP,
        FontId::proportional(54.0),
        theme::accent(),
    );
    let message = if app.is_busy() {
        app.busy_text()
    } else {
        "Drop IFC files or a project here".to_owned()
    };
    painter.text(
        center + Vec2::new(0.0, 14.0),
        Align2::CENTER_CENTER,
        message,
        FontId::proportional(22.0),
        theme::text(),
    );
    painter.text(
        center + Vec2::new(0.0, 44.0),
        Align2::CENTER_CENTER,
        if crate::platform::IS_WEB && app.is_busy() {
            // Loading runs on the page in the browser; say why it may pause.
            "The page may not respond until this is done."
        } else {
            "or click anywhere to browse. Several files are combined into one federated model."
        },
        FontId::proportional(14.0),
        theme::text_muted(),
    );
    if response.clicked() && !app.is_busy() {
        app.open_file_dialog(ui.ctx());
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    error_toasts(app, ui, rect);
    drop_overlay(ui, rect);
}

/// Pointer position as normalised device coordinates of the viewport.
fn ndc(rect: Rect, pos: Pos2) -> GVec2 {
    GVec2::new(
        (pos.x - rect.left()) / rect.width() * 2.0 - 1.0,
        1.0 - (pos.y - rect.top()) / rect.height() * 2.0,
    )
}

pub(crate) fn pointer_ray(app: &OpenCheckApp, rect: Rect, aspect: f32, pos: Pos2) -> Ray {
    app.camera.ray(ndc(rect, pos), aspect)
}

fn pick_at(app: &OpenCheckApp, rect: Rect, aspect: f32, pos: Pos2) -> Option<PickHit> {
    app.view
        .pick(&app.federation, &pointer_ray(app, rect, aspect, pos))
}

pub(crate) fn project(app: &OpenCheckApp, rect: Rect, aspect: f32, p: Vec3) -> Option<Pos2> {
    let clip = app.camera.view_proj(aspect) * p.extend(1.0);
    if clip.w <= 1e-4 {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    Some(Pos2::new(
        rect.left() + (ndc.x + 1.0) * 0.5 * rect.width(),
        rect.top() + (1.0 - ndc.y) * 0.5 * rect.height(),
    ))
}

/// Projects a convex polygon, first clipping away the part behind the camera
/// so a plane that passes under the viewer is still drawn.
fn project_polygon(app: &OpenCheckApp, rect: Rect, aspect: f32, polygon: &[Vec3]) -> Vec<Pos2> {
    const MIN_W: f32 = 1e-3;
    let view_proj = app.camera.view_proj(aspect);
    let clip: Vec<glam::Vec4> = polygon.iter().map(|p| view_proj * p.extend(1.0)).collect();
    let mut kept = Vec::with_capacity(clip.len() + 2);
    for (i, &current) in clip.iter().enumerate() {
        let next = clip[(i + 1) % clip.len()];
        if current.w >= MIN_W {
            kept.push(current);
        }
        if (current.w >= MIN_W) != (next.w >= MIN_W) {
            let t = (MIN_W - current.w) / (next.w - current.w);
            kept.push(current.lerp(next, t));
        }
    }
    kept.into_iter()
        .map(|c| {
            let ndc = c.truncate() / c.w;
            Pos2::new(
                rect.left() + (ndc.x + 1.0) * 0.5 * rect.width(),
                rect.top() + (1.0 - ndc.y) * 0.5 * rect.height(),
            )
        })
        .collect()
}

/// A point to anchor navigation on when the cursor is over empty space:
/// the same depth as the middle of the scene, along the cursor ray.
fn fallback_point(app: &OpenCheckApp, ray: &Ray) -> Vec3 {
    let center = app.scene_bounds.center();
    let depth = (center - ray.origin).dot(app.camera.forward()).max(1.0);
    ray.at(depth / ray.dir.dot(app.camera.forward()).max(0.05))
}

fn handle_navigation(
    app: &mut OpenCheckApp,
    ui: &egui::Ui,
    rect: Rect,
    response: &egui::Response,
    aspect: f32,
) {
    let pointer = response.interact_pointer_pos().or(response.hover_pos());

    // Orbit with the left button, around the point that was under the cursor.
    // In the top view of "Edit view" the left button draws instead, and while
    // walking it looks around (see handle_walk).
    let orbit = !app.is_editing_area() && app.nav.walk == Walk::Off;
    if orbit
        && response.drag_started_by(PointerButton::Primary)
        && let Some(pos) = pointer
    {
        let ray = pointer_ray(app, rect, aspect, pos);
        let hit = app.view.pick(&app.federation, &ray);
        app.nav.pivot = Some(hit.map_or_else(|| fallback_point(app, &ray), |h| h.point));
    }
    if orbit
        && response.dragged_by(PointerButton::Primary)
        && let Some(pivot) = app.nav.pivot
    {
        let d = response.drag_delta();
        app.camera
            .orbit(pivot, d.x * ORBIT_SPEED, -d.y * ORBIT_SPEED);
    }

    // Pan with the right or middle button; the grabbed point follows the cursor.
    let pan_buttons = [PointerButton::Secondary, PointerButton::Middle];
    if pan_buttons.iter().any(|b| response.drag_started_by(*b))
        && let Some(pos) = pointer
    {
        let ray = pointer_ray(app, rect, aspect, pos);
        let point = app
            .view
            .pick(&app.federation, &ray)
            .map_or_else(|| fallback_point(app, &ray), |h| h.point);
        app.nav.pan_depth = Some((point - app.camera.eye).dot(app.camera.forward()).max(0.1));
    }
    if pan_buttons.iter().any(|b| response.dragged_by(*b)) {
        let d = response.drag_delta();
        let depth = app.nav.pan_depth.unwrap_or(10.0);
        app.camera.pan(GVec2::new(d.x, d.y), depth, rect.height());
    }

    // Zoom towards whatever is under the cursor; walking steps instead.
    if response.hovered() && app.nav.walk == Walk::Off {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y + i.zoom_delta().ln() * 300.0);
        if scroll.abs() > 0.0
            && let Some(pos) = response.hover_pos()
        {
            let ray = pointer_ray(app, rect, aspect, pos);
            let target = pick_at(app, rect, aspect, pos)
                .map_or_else(|| fallback_point(app, &ray), |h| h.point);
            app.camera
                .zoom_towards(target, (-scroll * ZOOM_SPEED).exp());
        }
    }

    if response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    }
}

/// Eye height above the floor while walking, metres.
const EYE_HEIGHT: f32 = 1.6;
/// Highest step the walker climbs, and deepest it steps down, metres.
const STEP_UP: f32 = 0.6;
const STEP_DOWN: f32 = 3.0;
const LOOK_SPEED: f32 = 0.004;

/// Walking: placing the walker on a floor and looking around. Returns true
/// when a click placed the walker, so it does not also select.
fn handle_walk(
    app: &mut OpenCheckApp,
    ui: &egui::Ui,
    rect: Rect,
    response: &egui::Response,
    aspect: f32,
) -> bool {
    if app.nav.walk == Walk::Off {
        return false;
    }
    if app.nav.walk == Walk::Placing && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }
    // A click on a floor stands there (Ctrl+click while walking, so that a
    // plain click still selects).
    let place = match app.nav.walk {
        Walk::Placing => response.clicked(),
        _ => response.clicked() && ui.input(|i| i.modifiers.command),
    };
    if place
        && let Some(pos) = response.interact_pointer_pos()
        && let Some(hit) = pick_at(app, rect, aspect, pos)
    {
        // On a floor stand on it; on a wall, on the floor just in front of it.
        let spot = if hit.normal.z.abs() > 0.7 {
            hit.point
        } else {
            hit.point - pointer_ray(app, rect, aspect, pos).dir * 0.4
        };
        let ground = if hit.normal.z.abs() > 0.7 {
            hit.point.z
        } else {
            floor_below(app, spot + Vec3::Z * 0.2).unwrap_or(hit.point.z)
        };
        app.camera.eye = Vec3::new(spot.x, spot.y, ground + EYE_HEIGHT);
        app.camera.pitch = 0.0;
        app.nav.walk = Walk::Walking;
        return true;
    }
    if app.nav.walk == Walk::Walking {
        // Drag to turn the head; the eye stays where it is.
        if response.dragged_by(PointerButton::Primary) {
            let d = response.drag_delta();
            app.camera.yaw += d.x * LOOK_SPEED;
            app.camera.pitch = (app.camera.pitch - d.y * LOOK_SPEED).clamp(-1.4, 1.4);
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll.abs() > 0.0 {
                app.camera.walk(scroll * 0.01, 0.0, 0.0);
                follow_floor(app);
            }
        }
    }
    false
}

/// Highest floor surface below `from`, within [`STEP_DOWN`].
fn floor_below(app: &OpenCheckApp, from: Vec3) -> Option<f32> {
    let ray = Ray {
        origin: from,
        dir: -Vec3::Z,
    };
    app.view
        .pick(&app.federation, &ray)
        .filter(|h| h.distance <= STEP_DOWN + EYE_HEIGHT)
        .map(|h| h.point.z)
}

/// Keeps the eye at eye height over the floor: up small steps and stairs,
/// down when the floor drops. Without a floor below it stays level.
fn follow_floor(app: &mut OpenCheckApp) {
    let eye = app.camera.eye;
    let feet = eye.z - EYE_HEIGHT;
    if let Some(z) = floor_below(app, Vec3::new(eye.x, eye.y, feet + STEP_UP))
        && z >= feet - STEP_DOWN
    {
        app.camera.eye.z = z + EYE_HEIGHT;
    }
}

fn handle_selection(
    app: &mut OpenCheckApp,
    ui: &egui::Ui,
    rect: Rect,
    response: &egui::Response,
    aspect: f32,
) {
    let additive = ui.input(|i| i.modifiers.command || i.modifiers.shift);
    if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && let Some(id) = app.markers.hit(pos)
    {
        if additive {
            crate::markers::pick(app, &id);
        } else {
            // A plain click looks at one clash: the picks start over.
            app.checking.picked.clear();
            crate::markers::open(app, &id);
        }
        response.context_menu(|ui| {
            context_menu(app, ui);
        });
        return;
    }
    if response.double_clicked() {
        if let Some(pos) = response.interact_pointer_pos()
            && let Some(hit) = pick_at(app, rect, aspect, pos)
        {
            app.select(Some(hit.element), false);
            app.fit_element(hit.element);
        }
    } else if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
    {
        // With the markers on, a click beside them lets go of the clash
        // under review and the picks; the ticked clashes stay in view.
        if app.markers.on && !additive {
            app.release_finding();
        }
        let hit = pick_at(app, rect, aspect, pos);
        app.select(hit.map(|h| h.element), additive);
    }

    // Hover highlight, only while the pointer is resting over the view.
    let hover = if response.hovered() && !response.dragged() {
        response.hover_pos().map(|pos| {
            if app.nav.last_pointer == Some(pos) {
                return app.view.hover;
            }
            app.nav.last_pointer = Some(pos);
            pick_at(app, rect, aspect, pos).map(|h| h.element)
        })
    } else {
        Some(None)
    };
    if let Some(hover) = hover
        && hover != app.view.hover
    {
        app.view.hover = hover;
        app.view.modes_dirty = true;
    }
    if app.view.hover.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    if response.secondary_clicked()
        && let Some(pos) = response.interact_pointer_pos()
    {
        app.nav.context_hit = pick_at(app, rect, aspect, pos);
    }
    response.context_menu(|ui| {
        context_menu(app, ui);
    });
}

/// Laser reading under the cursor, point-to-point on Ctrl+click.
fn handle_measuring(
    app: &mut OpenCheckApp,
    ui: &egui::Ui,
    rect: Rect,
    response: &egui::Response,
    aspect: f32,
) {
    if app.view.hover.take().is_some() {
        app.view.modes_dirty = true;
    }
    let hit = (response.hovered() && !response.dragged())
        .then(|| response.hover_pos())
        .flatten()
        .and_then(|pos| pick_at(app, rect, aspect, pos));
    let point_mode = ui.input(|i| i.modifiers.command) || app.measure.start.is_some();

    app.measure.live = None;
    app.measure.dangling = None;
    app.measure.snap = match (point_mode, hit, response.hover_pos()) {
        (true, Some(hit), Some(pos)) => Some(snap_point(app, rect, aspect, pos, &hit)),
        _ => None,
    };
    if let Some(hit) = hit {
        if point_mode {
            if let (Some(start), Some(snap)) = (app.measure.start, app.measure.snap) {
                app.measure.live = Some(Measurement {
                    a: start,
                    b: snap.point,
                    kind: MeasureKind::PointToPoint,
                });
            }
        } else {
            let beam = measure::laser_ray(hit.point, hit.normal);
            match app.view.pick(&app.federation, &beam) {
                Some(end) => {
                    app.measure.live = Some(Measurement {
                        a: hit.point,
                        b: end.point,
                        kind: MeasureKind::Laser,
                    });
                }
                None => app.measure.dangling = Some((hit.point, hit.normal)),
            }
        }
    }

    if response.clicked() {
        // Snap again exactly where the button went down; the hover state of
        // this frame may already count as a drag.
        let clicked_snap = response.interact_pointer_pos().and_then(|pos| {
            let hit = pick_at(app, rect, aspect, pos)?;
            Some(snap_point(app, rect, aspect, pos, &hit))
        });
        match (point_mode, clicked_snap, app.measure.start) {
            (true, Some(snap), None) => app.measure.start = Some(snap.point),
            (true, Some(snap), Some(start)) => {
                app.measure.pinned.push(Measurement {
                    a: start,
                    b: snap.point,
                    kind: MeasureKind::PointToPoint,
                });
                app.measure.start = None;
            }
            (false, _, _) => {
                if let Some(live) = app.measure.live {
                    app.measure.pinned.push(live);
                }
            }
            _ => {}
        }
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }
    response.context_menu(|ui| {
        if ui
            .button(format!("{}  Clear measurements", icon::TRASH))
            .clicked()
        {
            app.measure.clear();
            ui.close();
        }
        if ui.button(format!("{}  Stop measuring", icon::X)).clicked() {
            app.measure.toggle();
            ui.close();
        }
    });
}

/// Screen distance within which corners and edges catch the cursor.
const SNAP_CORNER_PX: f32 = 14.0;
const SNAP_EDGE_PX: f32 = 9.0;

/// The point a point-to-point click lands on: a nearby corner, else a nearby
/// edge, else the surface under the cursor. Corners and edges of all elements
/// around the hit count, so junctions between elements snap too.
fn snap_point(
    app: &mut OpenCheckApp,
    rect: Rect,
    aspect: f32,
    cursor: Pos2,
    hit: &PickHit,
) -> Snap {
    let surface = Snap {
        point: hit.point,
        kind: SnapKind::Surface,
    };
    let ray = pointer_ray(app, rect, aspect, cursor);
    let depth = hit.point.distance(app.camera.eye);
    let world_per_pixel = app.camera.world_per_pixel(depth, rect.height());
    let radius = SNAP_CORNER_PX * world_per_pixel * 1.5;

    let mut candidates = Candidates::new();
    for (model_id, transform, index) in app.view.elements_near(hit.point, radius) {
        let Some(model) = app.federation.get(model_id) else {
            continue;
        };
        for &mesh_index in &model.elements[index].meshes {
            let features = app
                .measure
                .edges
                .get(model_id, mesh_index, &model.meshes[mesh_index]);
            candidates.add(&features, &transform);
        }
    }

    let screen_distance =
        |p: Vec3| project(app, rect, aspect, p).map_or(f32::INFINITY, |s| s.distance(cursor));
    // Nearest candidates first; the first one the camera can actually see wins.
    let ranked = |points: Vec<Vec3>, max_px: f32| {
        let mut near: Vec<(f32, Vec3)> = points
            .into_iter()
            .filter(|p| app.view.is_visible_point(*p))
            .map(|p| (screen_distance(p), p))
            .filter(|(d, _)| *d <= max_px)
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near.into_iter()
            .take(8)
            .map(|(_, p)| p)
            .find(|p| in_sight(app, *p, world_per_pixel))
    };

    if let Some(point) = ranked(candidates.corners.clone(), SNAP_CORNER_PX) {
        return Snap {
            point,
            kind: SnapKind::Corner,
        };
    }
    let edge_points = candidates
        .edges
        .iter()
        .map(|[a, b]| ray_segment_closest(&ray, *a, *b).1)
        .collect();
    match ranked(edge_points, SNAP_EDGE_PX) {
        Some(point) => Snap {
            point,
            kind: SnapKind::Edge,
        },
        None => surface,
    }
}

/// Whether nothing blocks the line of sight from the camera to `p`.
/// Points on an edge sit exactly where surfaces meet, so a little slack
/// (a couple of pixels at that distance) is allowed.
fn in_sight(app: &OpenCheckApp, p: Vec3, world_per_pixel_at_hit: f32) -> bool {
    let eye = app.camera.eye;
    let distance = eye.distance(p);
    if distance < 1e-4 {
        return true;
    }
    let ray = Ray {
        origin: eye,
        dir: (p - eye) / distance,
    };
    let slack = (world_per_pixel_at_hit * 2.0).max(0.002);
    app.view
        .pick(&app.federation, &ray)
        .is_none_or(|h| h.distance >= distance - slack)
}

fn context_menu(app: &mut OpenCheckApp, ui: &mut egui::Ui) {
    let has_selection = !app.view.selection.is_empty();
    let item = |ui: &mut egui::Ui, enabled: bool, label: String| {
        ui.add_enabled(enabled, egui::Button::new(label)).clicked()
    };
    let on = app.markers.on;
    if item(
        ui,
        app.checking.report.is_some(),
        format!(
            "{}  {} clash markers (K)",
            icon::CROSSHAIR,
            if on { "Hide" } else { "Show" }
        ),
    ) {
        app.markers.toggle();
        ui.close();
    }
    if on {
        ui.horizontal(|ui| {
            ui.add_space(22.0);
            ui.label("within");
            ui.add(
                egui::DragValue::new(&mut app.markers.distance)
                    .range(2.0..=200.0)
                    .speed(0.5)
                    .max_decimals(0)
                    .suffix(" m"),
            );
        });
    }
    if app.checking.selected.is_some()
        && !app.finding_window_open
        && item(ui, true, format!("{}  Finding", icon::CROSSHAIR))
    {
        app.finding_window_open = true;
        ui.close();
    }
    ui.separator();
    // The Model tab has its properties panel; the others a window that can
    // be closed and is brought back from here.
    if app.tab != crate::app::Tab::Model {
        if item(ui, true, format!("{}  Properties", icon::LIST_BULLETS)) {
            app.properties.open = true;
            app.properties.closed = false;
            ui.close();
        }
        ui.separator();
    }
    if item(
        ui,
        has_selection,
        format!("{}  Zoom to selection", icon::CORNERS_OUT),
    ) {
        app.fit_selection();
        ui.close();
    }
    if item(
        ui,
        has_selection,
        format!("{}  Section above selection", icon::SCISSORS),
    ) {
        app.section_at_selection();
        ui.close();
    }
    // A cut parallel to the face that was right-clicked, e.g. a vertical
    // one along a wall: what is in front of the face is cut away.
    if let Some(hit) = app.nav.context_hit
        && item(
            ui,
            true,
            format!("{}  Section parallel to this face", icon::SCISSORS),
        )
    {
        app.view.section = Some(crate::scene::SectionPlane {
            point: hit.point + hit.normal * 0.002,
            normal: hit.normal,
        });
        ui.close();
    }
    if item(
        ui,
        has_selection,
        format!("{}  Isolate", icon::SELECTION_FOREGROUND),
    ) {
        app.isolate_selection();
        ui.close();
    }
    if item(ui, has_selection, format!("{}  Hide", icon::EYE_SLASH)) {
        app.hide_selection();
        ui.close();
    }
    ui.separator();
    if item(ui, true, format!("{}  Show all", icon::EYE)) {
        app.show_all();
        ui.close();
    }
}

fn handle_keyboard(app: &mut OpenCheckApp, ui: &egui::Ui, response: &egui::Response) {
    if ui.ctx().egui_wants_keyboard_input() && !response.has_focus() {
        return;
    }
    let pressed = |key: egui::Key| ui.input(|i| i.key_pressed(key) && !i.modifiers.command);
    let shift = ui.input(|i| i.modifiers.shift);
    if pressed(egui::Key::F) {
        app.fit_selection();
    }
    if pressed(egui::Key::Home) {
        app.fit_all();
    }
    if pressed(egui::Key::Escape) {
        if app.nav.walk != Walk::Off {
            app.nav.walk = Walk::Off;
        } else if app.measure.start.is_some() {
            app.measure.start = None;
        } else if app.measure.active {
            app.measure.toggle();
        } else if app.view.selection.is_empty() {
            app.show_all();
        } else {
            app.select(None, false);
        }
    }
    if pressed(egui::Key::K) {
        if app.tab == crate::app::Tab::Visual {
            app.visual.marks = !app.visual.marks;
        } else if app.checking.report.is_some() {
            app.markers.toggle();
        }
    }
    if pressed(egui::Key::Delete) && app.measure.active {
        app.measure.clear();
    }
    if pressed(egui::Key::H) {
        if shift {
            app.show_all();
        } else {
            app.hide_selection();
        }
    }
    if pressed(egui::Key::I) {
        app.isolate_selection();
    }
    if pressed(egui::Key::X) {
        app.toggle_xray();
    }
    if pressed(egui::Key::C) {
        app.toggle_section();
    }
    // Held down, Z repeats: that is not the double press that copies ids.
    let z = ui.input(|i| {
        !i.modifiers.command
            && i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Z,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
    });
    if z && let Some(ids) = app.press_z(ui.input(|i| i.time)) {
        ui.ctx().copy_text(ids);
    }
    if pressed(egui::Key::M) {
        app.measure.toggle();
    }
    if pressed(egui::Key::P) {
        app.toggle_parallel();
    }

    // Walk with WASD / arrow keys; Q and E move down and up.
    let speed = ui.input(|i| {
        let step = i.stable_dt.min(0.1) * if i.modifiers.shift { 12.0 } else { 4.0 };
        let axis = |pos: &[egui::Key], neg: &[egui::Key]| {
            let p = pos.iter().any(|k| i.key_down(*k)) as i32;
            let n = neg.iter().any(|k| i.key_down(*k)) as i32;
            (p - n) as f32 * step
        };
        (
            axis(
                &[egui::Key::W, egui::Key::ArrowUp],
                &[egui::Key::S, egui::Key::ArrowDown],
            ),
            axis(
                &[egui::Key::D, egui::Key::ArrowRight],
                &[egui::Key::A, egui::Key::ArrowLeft],
            ),
            axis(&[egui::Key::E], &[egui::Key::Q]),
        )
    });
    if speed != (0.0, 0.0, 0.0) && !ui.input(|i| i.modifiers.command) {
        if app.nav.walk == Walk::Walking {
            app.camera.walk(speed.0, speed.1, 0.0);
            follow_floor(app);
        } else {
            app.camera.walk(speed.0, speed.1, speed.2);
        }
        ui.ctx().request_repaint();
    }
}

// ---- Section ---------------------------------------------------------------

/// The cut plane outline and the scissors handle that drags it up and down.
/// Where on screen a point is, kept inside `inner`: a point outside it, or
/// behind the camera, is moved to the edge of `inner` in its direction.
/// Returns the position and, when moved, the unit direction it lies in.
fn pin_to(
    app: &OpenCheckApp,
    rect: Rect,
    aspect: f32,
    p: Vec3,
    inner: Rect,
) -> (Pos2, Option<Vec2>) {
    let clip = app.camera.view_proj(aspect) * p.extend(1.0);
    // Behind the camera the projection is mirrored; flip it back.
    let w = clip.w.abs().max(1e-4);
    let sign = if clip.w < 0.0 { -1.0 } else { 1.0 };
    let ndc = Vec2::new(clip.x / w, clip.y / w) * sign;
    let screen = Pos2::new(
        rect.left() + (ndc.x + 1.0) * 0.5 * rect.width(),
        rect.top() + (1.0 - ndc.y) * 0.5 * rect.height(),
    );
    if clip.w > 0.0 && inner.contains(screen) {
        return (screen, None);
    }
    let c = inner.center();
    let mut d = screen - c;
    if clip.w <= 0.0 {
        // Straight behind: show it below.
        if d.length_sq() < 1.0 {
            d = Vec2::Y;
        }
    }
    let d = d.normalized();
    let half = inner.size() / 2.0;
    let t = [
        if d.x.abs() > 1e-6 {
            half.x / d.x.abs()
        } else {
            f32::INFINITY
        },
        if d.y.abs() > 1e-6 {
            half.y / d.y.abs()
        } else {
            f32::INFINITY
        },
    ]
    .into_iter()
    .fold(f32::INFINITY, f32::min);
    (c + d * t, Some(d))
}

fn section_handle(app: &mut OpenCheckApp, ui: &mut egui::Ui, rect: Rect, aspect: f32) {
    let Some(section) = app.view.section else {
        return;
    };
    let painter = ui.painter_at(rect);

    // Outline of the plane over the extent of the model.
    let b = app.scene_bounds;
    let margin = b.size().max_element() * 0.05;
    let corners = if section.is_horizontal() {
        let z = section.point.z;
        [
            Vec3::new(b.min.x - margin, b.min.y - margin, z),
            Vec3::new(b.max.x + margin, b.min.y - margin, z),
            Vec3::new(b.max.x + margin, b.max.y + margin, z),
            Vec3::new(b.min.x - margin, b.max.y + margin, z),
        ]
    } else {
        // A square on the plane, around where the model's middle meets it.
        let n = section.normal;
        let centre = b.center() - n * (b.center() - section.point).dot(n);
        let helper = if n.z.abs() < 0.9 { Vec3::Z } else { Vec3::X };
        let u = n.cross(helper).normalize();
        let v = n.cross(u);
        let half = b.size().length() * 0.55;
        [
            centre + (u + v) * half,
            centre + (u - v) * half,
            centre - (u + v) * half,
            centre - (u - v) * half,
        ]
    };
    let points = project_polygon(app, rect, aspect, &corners);
    if points.len() >= 3 {
        painter.add(Shape::convex_polygon(
            points.clone(),
            theme::accent().gamma_multiply(0.08),
            Stroke::NONE,
        ));
        painter.add(Shape::closed_line(
            points,
            Stroke::new(1.5, theme::accent().gamma_multiply(0.8)),
        ));
    }

    let anchor = section.point;
    // Where the handle can sit: clear of the storey bar, the tool bar and
    // the label beside it. Panned away, it stays at the edge on the side
    // the section is.
    let inner = Rect::from_min_max(
        rect.min + Vec2::new(30.0, 80.0),
        rect.max - Vec2::new(180.0, tool_bar_size(rect).1 + 46.0),
    );
    // A narrow view has no room for all that: keep clear of the edges only.
    let inner = if inner.width() < 40.0 || inner.height() < 40.0 {
        rect.shrink(24.0)
    } else {
        inner
    };
    let (center, pinned) = pin_to(app, rect, aspect, anchor, inner);
    let handle = Rect::from_center_size(center, Vec2::splat(38.0));
    let response = ui.interact(
        handle,
        ui.id().with("section_handle"),
        Sense::click_and_drag(),
    );

    if response.dragged() {
        // How many pixels one metre along the normal moves on screen at the
        // handle; with the handle pinned to the edge, at the section's
        // distance.
        let at = project(app, rect, aspect, anchor);
        let above = project(app, rect, aspect, anchor + section.normal);
        let dz = match (at, above) {
            (Some(at), Some(above)) if (above - at).length_sq() > 1e-3 => {
                let per_metre = above - at;
                response.drag_delta().dot(per_metre) / per_metre.length_sq()
            }
            _ => {
                let distance = app.camera.eye.distance(anchor).max(1.0);
                let per_pixel = app.camera.world_per_pixel(distance, rect.height());
                -response.drag_delta().y * per_pixel
            }
        };
        if let Some(s) = &mut app.view.section {
            s.point += s.normal * dz;
        }
    }
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
    }
    if response.double_clicked() {
        app.view.section = None;
    }

    let active = response.hovered() || response.dragged();
    painter.circle_filled(
        center,
        17.0,
        if active {
            theme::accent()
        } else {
            theme::panel()
        },
    );
    painter.circle_stroke(center, 17.0, Stroke::new(2.0, theme::accent()));
    painter.text(
        center,
        Align2::CENTER_CENTER,
        icon::SCISSORS,
        FontId::proportional(19.0),
        if active {
            theme::on_accent()
        } else {
            theme::accent()
        },
    );
    // Arrows hint which way the handle moves: up and down, or along the
    // normal of a tilted plane as it shows on screen.
    let along = match (
        project(app, rect, aspect, anchor),
        project(app, rect, aspect, anchor + section.normal),
    ) {
        (Some(a), Some(b)) if (b - a).length() > 1.0 => (b - a).normalized(),
        _ => -Vec2::Y,
    };
    for sign in [1.0, -1.0] {
        let d = along * sign;
        let tip = center + d * 33.0;
        let side = Vec2::new(-d.y, d.x) * 5.0;
        painter.add(Shape::convex_polygon(
            vec![tip, center + d * 25.0 + side, center + d * 25.0 - side],
            theme::accent(),
            Stroke::NONE,
        ));
    }
    // Pinned: a small arrow points to where the section is.
    if let Some(towards) = pinned {
        let tip = center + towards * 30.0;
        let side = Vec2::new(-towards.y, towards.x) * 6.0;
        painter.add(Shape::convex_polygon(
            vec![
                tip,
                center + towards * 21.0 + side,
                center + towards * 21.0 - side,
            ],
            theme::accent(),
            Stroke::NONE,
        ));
    }
    let label = if section.is_horizontal() {
        let elevation = app.federation.origin().z + section.point.z as f64;
        format!("Section  {elevation:+.3} m")
    } else {
        "Section".to_owned()
    };
    label_box(
        &painter,
        center + Vec2::new(26.0, 0.0),
        Align2::LEFT_CENTER,
        &label,
        theme::accent(),
    );
    response.on_hover_text(
        "Drag to move the section (up and down, or along a tilted plane's normal). \
         Double click to remove it.",
    );
}

/// A target ring on the point of the finding under review.
/// The blocked part of a free zone, as a wire box.
fn draw_focus_zones(app: &OpenCheckApp, ui: &egui::Ui, rect: Rect, aspect: f32) {
    let zones = app.focus_zones();
    if zones.is_empty() {
        return;
    }
    let painter = ui.painter_at(rect);
    let color = Color32::from_rgb(214, 40, 60);
    for corners in &zones {
        let screen: Vec<Option<Pos2>> = corners
            .iter()
            .map(|c| project(app, rect, aspect, *c))
            .collect();
        // Corner i has bit 0 along the run, bit 1 across, bit 2 up: an edge
        // joins corners that differ in one bit.
        for i in 0..8 {
            for bit in [1, 2, 4] {
                if i & bit != 0 {
                    continue;
                }
                if let (Some(p), Some(q)) = (screen[i], screen[i | bit]) {
                    painter.line_segment([p, q], Stroke::new(4.0, Color32::from_white_alpha(170)));
                    painter.line_segment([p, q], Stroke::new(2.0, color));
                }
            }
        }
    }
}

fn draw_focus_marker(app: &OpenCheckApp, ui: &egui::Ui, rect: Rect, aspect: f32) {
    if app.markers.on && !app.is_capturing() {
        return;
    }
    let Some(p) = app
        .focus_point()
        .and_then(|p| project(app, rect, aspect, p))
    else {
        return;
    };
    let painter = ui.painter_at(rect);
    let color = Color32::from_rgb(214, 40, 60);
    for (radius, width) in [(16.0, 4.0), (16.0, 2.0)] {
        let c = if width > 3.0 { Color32::WHITE } else { color };
        painter.circle_stroke(p, radius, Stroke::new(width, c));
    }
    for d in [Vec2::X, -Vec2::X, Vec2::Y, -Vec2::Y] {
        painter.line_segment([p + d * 10.0, p + d * 24.0], Stroke::new(2.0, color));
    }
}

// ---- Measurements ------------------------------------------------------------

fn draw_measurements(app: &OpenCheckApp, ui: &egui::Ui, rect: Rect, aspect: f32) {
    let painter = ui.painter_at(rect);
    for m in &app.measure.pinned {
        draw_measurement(app, &painter, rect, aspect, m, theme::accent());
    }
    if let Some(m) = &app.measure.live {
        let color = match m.kind {
            MeasureKind::Laser => LASER,
            MeasureKind::PointToPoint => theme::accent(),
        };
        draw_measurement(app, &painter, rect, aspect, m, color);
    }
    if let Some((point, normal)) = app.measure.dangling
        && let (Some(a), Some(b)) = (
            project(app, rect, aspect, point),
            project(app, rect, aspect, point + normal * 2.0),
        )
    {
        painter.add(Shape::dashed_line(
            &[a, b],
            Stroke::new(2.0, LASER),
            6.0,
            4.0,
        ));
        painter.circle_filled(a, 4.0, LASER);
        label_box(&painter, b, Align2::LEFT_CENTER, "no surface", LASER);
    }
    if let Some(start) = app.measure.start
        && let Some(p) = project(app, rect, aspect, start)
    {
        painter.circle_filled(p, 5.0, theme::accent());
        painter.circle_stroke(p, 9.0, Stroke::new(1.5, theme::accent()));
    }
    if let Some(snap) = app.measure.snap
        && let Some(p) = project(app, rect, aspect, snap.point)
    {
        draw_snap_marker(&painter, p, snap.kind);
    }
}

/// CAD-style snap markers: square for a corner, diamond for an edge,
/// circle for a plain surface point.
fn draw_snap_marker(painter: &egui::Painter, p: Pos2, kind: SnapKind) {
    let color = Color32::from_rgb(20, 170, 90);
    let stroke = Stroke::new(2.0, color);
    let halo = Stroke::new(4.0, Color32::WHITE);
    let (label, shape) = match kind {
        SnapKind::Corner => {
            let r = Rect::from_center_size(p, Vec2::splat(13.0));
            (
                "Corner",
                Shape::closed_line(
                    vec![
                        r.left_top(),
                        r.right_top(),
                        r.right_bottom(),
                        r.left_bottom(),
                    ],
                    stroke,
                ),
            )
        }
        SnapKind::Edge => {
            let d = 8.0;
            let points = vec![
                p + Vec2::new(0.0, -d),
                p + Vec2::new(d, 0.0),
                p + Vec2::new(0.0, d),
                p + Vec2::new(-d, 0.0),
            ];
            ("Edge", Shape::closed_line(points, stroke))
        }
        SnapKind::Surface => ("", Shape::circle_stroke(p, 6.0, stroke)),
    };
    let mut halo_shape = shape.clone();
    match &mut halo_shape {
        Shape::Path(path) => path.stroke = halo.into(),
        Shape::Circle(circle) => circle.stroke = halo,
        _ => {}
    }
    painter.add(halo_shape);
    painter.add(shape);
    painter.circle_filled(p, 2.0, color);
    if !label.is_empty() {
        label_box(
            painter,
            p + Vec2::new(12.0, -14.0),
            Align2::LEFT_BOTTOM,
            label,
            color,
        );
    }
}

fn draw_measurement(
    app: &OpenCheckApp,
    painter: &egui::Painter,
    rect: Rect,
    aspect: f32,
    m: &Measurement,
    color: Color32,
) {
    let (Some(a), Some(b)) = (
        project(app, rect, aspect, m.a),
        project(app, rect, aspect, m.b),
    ) else {
        return;
    };
    painter.line_segment([a, b], Stroke::new(3.0, Color32::WHITE));
    painter.line_segment([a, b], Stroke::new(1.8, color));
    for p in [a, b] {
        painter.circle_filled(p, 4.5, Color32::WHITE);
        painter.circle_filled(p, 3.2, color);
    }
    label_box(
        painter,
        a.lerp(b, 0.5),
        Align2::CENTER_CENTER,
        &m.label(),
        color,
    );
}

/// Text on a white rounded plate, readable on any background.
fn label_box(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, color: Color32) {
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(13.0), color);
    let rect = align
        .anchor_size(pos, galley.size())
        .expand2(Vec2::new(7.0, 4.0));
    painter.rect_filled(rect, 6.0, theme::panel());
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0, color), egui::StrokeKind::Inside);
    painter.galley(rect.min + Vec2::new(7.0, 4.0), galley, color);
}

/// The tool bar's size: on a narrow view its buttons wrap onto more rows
/// instead of being cut off.
fn tool_bar_size(view: Rect) -> (f32, f32) {
    const FULL_WIDTH: f32 = 690.0;
    let width = FULL_WIDTH.min(view.width() - 16.0).max(60.0);
    let rows = (FULL_WIDTH / width).ceil();
    (width, 46.0 + (rows - 1.0) * 42.0)
}

/// Where hint cards go: just above the tool bar.
fn hint_y(view: Rect) -> f32 {
    view.bottom() - tool_bar_size(view).1 - 40.0
}

fn walk_hint(app: &OpenCheckApp, ui: &mut egui::Ui, view: Rect) {
    let text = if app.nav.walk == Walk::Placing {
        "Click a floor to stand there  ·  Esc cancels"
    } else {
        "W A S D walk (Shift = faster)  ·  drag to look around  ·  scroll steps  ·  Ctrl+click a floor to move there  ·  Esc stops"
    };
    let rect = Rect::from_center_size(
        Pos2::new(view.center().x, hint_y(view)),
        Vec2::new(620.0_f32.min(view.width() - 16.0), 34.0),
    );
    overlay(ui, rect, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::PERSON_SIMPLE_WALK).color(theme::text()));
            ui.add(egui::Label::new(RichText::new(text).small()).truncate())
                .on_hover_text(text);
        });
    });
}

fn measure_hint(app: &OpenCheckApp, ui: &mut egui::Ui, view: Rect) {
    let text = if app.measure.start.is_some() {
        "Click the second point  ·  Esc cancels"
    } else {
        "Laser: point at a surface, click to keep  ·  Ctrl+click: point to point  ·  Del clears"
    };
    let rect = Rect::from_center_size(
        Pos2::new(view.center().x, hint_y(view)),
        Vec2::new(560.0, 34.0),
    );
    overlay(ui, rect, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::RULER).color(LASER));
            ui.label(RichText::new(text).small());
        });
    });
}

// ---- Floating toolbars -------------------------------------------------------

/// A row of icon buttons inside a floating card.
fn icon_button(ui: &mut egui::Ui, glyph: &str, active: bool, tooltip: &str) -> egui::Response {
    let text = RichText::new(glyph).size(19.0).color(if active {
        theme::accent()
    } else {
        theme::text()
    });
    ui.add(
        egui::Button::selectable(active, text)
            .min_size(Vec2::splat(34.0))
            .corner_radius(7),
    )
    .on_hover_text(tooltip)
}

fn overlay(ui: &mut egui::Ui, rect: Rect, add: impl FnOnce(&mut egui::Ui)) {
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        theme::floating_frame().show(ui, add);
    });
}

fn tool_bar(app: &mut OpenCheckApp, ui: &mut egui::Ui, view: Rect) {
    let (width, height) = tool_bar_size(view);
    let rect = Rect::from_center_size(
        Pos2::new(view.center().x, view.bottom() - 11.0 - height / 2.0),
        Vec2::new(width, height),
    );
    overlay(ui, rect, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if icon_button(ui, icon::HOUSE, false, "Fit everything in view (Home)").clicked() {
                app.fit_all();
            }
            let has_selection = !app.view.selection.is_empty();
            if icon_button(ui, icon::CORNERS_OUT, false, "Zoom to selection (F)").clicked() {
                app.fit_selection();
            }
            let ortho = app.camera.ortho;
            if icon_button(
                ui,
                icon::PERSPECTIVE,
                ortho,
                "Parallel view: no perspective, as an elevation or a plan (P)",
            )
            .clicked()
            {
                app.toggle_parallel();
            }
            ui.menu_button(RichText::new(icon::CUBE_FOCUS).size(19.0), |ui| {
                ui.set_min_width(200.0);
                for (direction, label) in [
                    (ViewFrom::Top, "Top (plan)"),
                    (ViewFrom::South, "Front, from the south"),
                    (ViewFrom::North, "Back, from the north"),
                    (ViewFrom::West, "Left, from the west"),
                    (ViewFrom::East, "Right, from the east"),
                ] {
                    if ui.button(label).clicked() {
                        app.view_from(direction);
                        ui.close();
                    }
                }
                ui.separator();
                ui.label(
                    RichText::new("Side views are parallel: elevations without perspective.")
                        .small()
                        .color(theme::text_muted()),
                );
            })
            .response
            .on_hover_text("Look straight from above or from a side");
            ui.separator();
            let isolated = app.view.isolated.is_some();
            if icon_button(
                ui,
                icon::SELECTION_FOREGROUND,
                isolated,
                "Isolate selection (I)",
            )
            .clicked()
            {
                if isolated {
                    app.view.isolated = None;
                    app.view.modes_dirty = true;
                } else if has_selection {
                    app.isolate_selection();
                }
            }
            if icon_button(ui, icon::EYE_SLASH, false, "Hide selection (H)").clicked() {
                app.hide_selection();
            }
            if icon_button(ui, icon::EYE, false, "Show everything (Shift+H)").clicked() {
                app.show_all();
            }
            ui.separator();
            let reviewing = app.view.focus.is_some();
            if reviewing {
                // The rest of the model around the findings: shown, ghosted or left out.
                let button = icon_button(
                    ui,
                    icon::CUBE_TRANSPARENT,
                    !app.view.show_context,
                    "The rest of the model around the findings: shown, ghosted or hidden \
                     (X switches ghosting)",
                );
                egui::Popup::menu(&button).show(|ui| {
                    ui.set_min_width(220.0);
                    ui.label(
                        RichText::new("The rest of the model")
                            .small()
                            .color(theme::text_muted()),
                    );
                    let current = match (app.view.show_context, app.view.hide_context) {
                        (true, _) => 0,
                        (false, false) => 1,
                        (false, true) => 2,
                    };
                    for (choice, label) in [
                        (0, "Shown"),
                        (1, "Ghosted: faint and grey (X)"),
                        (2, "Hidden: only the findings' elements"),
                    ] {
                        if ui.radio(current == choice, label).clicked() {
                            app.view.show_context = choice == 0;
                            app.view.hide_context = choice == 2;
                            app.view.modes_dirty = true;
                            ui.close();
                        }
                    }
                });
            } else if app.view.paint.is_some() {
                // A visual check's colours: the elements it does not colour.
                let button = icon_button(
                    ui,
                    icon::CUBE_TRANSPARENT,
                    app.view.paint_rest != crate::scene::PaintRest::Shown,
                    "The elements the visual check does not colour: shown, ghosted or hidden",
                );
                egui::Popup::menu(&button).show(|ui| {
                    ui.set_min_width(220.0);
                    ui.label(
                        RichText::new("The other elements")
                            .small()
                            .color(theme::text_muted()),
                    );
                    if crate::visual_ui::rest_choices(app, ui) {
                        ui.close();
                    }
                });
            } else if icon_button(ui, icon::CUBE_TRANSPARENT, app.view.xray, "X-ray (X)").clicked()
            {
                app.toggle_xray();
            }
            let sectioned = app.view.section.is_some();
            if icon_button(
                ui,
                icon::SCISSORS,
                sectioned,
                "Section: cut just above the selected object (C)",
            )
            .clicked()
            {
                app.toggle_section();
            }
            if icon_button(ui, icon::RULER, app.measure.active, "Measure (M)").clicked() {
                app.measure.toggle();
            }
            if icon_button(ui, icon::SQUARE_HALF, app.view.show_spaces, "Show spaces").clicked() {
                app.view.show_spaces = !app.view.show_spaces;
                app.view.modes_dirty = true;
            }
            ui.separator();
            if icon_button(
                ui,
                icon::PERSON_SIMPLE_WALK,
                app.nav.walk != Walk::Off,
                "Walk: click a floor to stand on it, then W A S D to walk and drag to look \
                 around (Esc stops)",
            )
            .clicked()
            {
                app.nav.walk = if app.nav.walk == Walk::Off {
                    Walk::Placing
                } else {
                    Walk::Off
                };
            }
            if app.tab == crate::app::Tab::Visual {
                // The same button as the clash markers, for the marks of the
                // visual check: the arrows and rings on the elements it points out.
                if icon_button(
                    ui,
                    icon::CROSSHAIR,
                    app.visual.marks,
                    "Marks of the visual check (K): the arrows and rings on the elements \
                     it points out",
                )
                .clicked()
                {
                    app.visual.marks = !app.visual.marks;
                }
            } else if app.checking.report.is_some() {
                let button = icon_button(
                    ui,
                    icon::CROSSHAIR,
                    app.markers.on,
                    "Clash markers (K): the clashes in sight nearby. Right-click to choose \
                     which: the same filters as the Check tab, and the distance",
                );
                if button.clicked() {
                    app.markers.toggle();
                }
                button.context_menu(|ui| crate::results_ui::marker_menu(app, ui));
            }
            if app.tab != crate::app::Tab::Model {
                ui.separator();
                if icon_button(
                    ui,
                    icon::LIST_BULLETS,
                    app.properties.open,
                    "Properties of the selected element",
                )
                .clicked()
                {
                    let open = !app.properties.open;
                    app.properties.open = open;
                    app.properties.closed = !open;
                }
            }
            let filtered =
                !app.view.hidden.is_empty() || isolated || app.view.storey_filter.is_some();
            if filtered {
                ui.label(RichText::new("filtered").small().color(theme::text_muted()));
            }
        });
    });
}

fn storey_bar(app: &mut OpenCheckApp, ui: &mut egui::Ui, view: Rect) {
    let storeys = app.view.storey_names(&app.federation);
    if storeys.is_empty() {
        return;
    }
    let rect = Rect::from_min_size(
        view.left_top() + Vec2::new(12.0, 12.0),
        Vec2::new(260.0, 44.0),
    );
    overlay(ui, rect, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::STACK).size(18.0));
            let current = app
                .view
                .storey_filter
                .clone()
                .unwrap_or_else(|| "All storeys".to_owned());
            let mut choice = app.view.storey_filter.clone();
            egui::ComboBox::from_id_salt("storey_filter")
                .selected_text(current)
                .width(190.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, None, "All storeys");
                    for name in storeys.iter().rev() {
                        ui.selectable_value(&mut choice, Some(name.clone()), name);
                    }
                });
            if choice != app.view.storey_filter {
                app.view.storey_filter = choice;
                app.view.modes_dirty = true;
            }
        });
    });
}

fn error_toasts(app: &mut OpenCheckApp, ui: &mut egui::Ui, view: Rect) {
    let mut dismissed = None;
    for (i, message) in app.errors.iter().enumerate() {
        let rect = Rect::from_center_size(
            Pos2::new(view.center().x, view.top() + 34.0 + i as f32 * 52.0),
            Vec2::new(520.0, 44.0),
        );
        overlay(ui, rect, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon::WARNING)
                        .size(18.0)
                        .color(theme::danger()),
                );
                ui.label(message);
                if ui.small_button(icon::X).clicked() {
                    dismissed = Some(i);
                }
            });
        });
    }
    if let Some(i) = dismissed {
        app.errors.remove(i);
    }

    // Notices sit below the errors and fade after a few seconds.
    const NOTICE_SECONDS: f64 = 6.0;
    let now = ui.input(|i| i.time);
    app.notices
        .retain(|(_, shown)| shown.is_none_or(|t| now - t < NOTICE_SECONDS));
    let mut dismissed = None;
    for (i, (message, shown)) in app.notices.iter_mut().enumerate() {
        shown.get_or_insert(now);
        let row = (app.errors.len() + i) as f32;
        let rect = Rect::from_center_size(
            Pos2::new(view.center().x, view.top() + 34.0 + row * 52.0),
            Vec2::new(520.0, 44.0),
        );
        overlay(ui, rect, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::INFO).size(18.0).color(theme::accent()));
                ui.label(message.as_str());
                if ui.small_button(icon::X).clicked() {
                    dismissed = Some(i);
                }
            });
        });
    }
    if let Some(i) = dismissed {
        app.notices.remove(i);
    }
    if !app.notices.is_empty() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));
    }
}

fn drop_overlay(ui: &egui::Ui, rect: Rect) {
    let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
    if hovering {
        let painter = ui.painter();
        painter.rect_filled(rect.shrink(8.0), 12.0, theme::accent().gamma_multiply(0.12));
        painter.rect_stroke(
            rect.shrink(8.0),
            12.0,
            Stroke::new(2.0, theme::accent()),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Release to add models",
            FontId::proportional(22.0),
            Color32::from_rgb(20, 60, 140),
        );
    }
}

/// Where a fixed view looks from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewFrom {
    Top,
    South,
    North,
    West,
    East,
}

impl OpenCheckApp {
    /// Parallel view on or off, keeping the scale of what is in the middle.
    pub fn toggle_parallel(&mut self) {
        let bounds = self.visible_or_scene_bounds();
        let depth = if bounds.is_empty() {
            10.0
        } else {
            (bounds.center() - self.camera.eye).dot(self.camera.forward())
        };
        self.camera
            .set_ortho(!self.camera.ortho, depth, &self.scene_bounds);
    }

    /// Looks at everything shown from above or straight from a side; the
    /// side views are parallel, as elevations.
    pub fn view_from(&mut self, from: ViewFrom) {
        use std::f32::consts::{FRAC_PI_2, PI};
        let (yaw, pitch) = match from {
            ViewFrom::Top => (0.0, -89.9_f32.to_radians()),
            ViewFrom::South => (0.0, 0.0),
            ViewFrom::North => (PI, 0.0),
            ViewFrom::West => (FRAC_PI_2, 0.0),
            ViewFrom::East => (-FRAC_PI_2, 0.0),
        };
        self.camera.yaw = yaw;
        self.camera.pitch = pitch;
        if from != ViewFrom::Top {
            self.camera.ortho = true;
        }
        self.fit_all();
    }
}
