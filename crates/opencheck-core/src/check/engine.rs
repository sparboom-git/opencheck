//! Runs rulesets against a federation.
//!
//! For each rule the two element groups are paired up with a sweep over
//! bounding boxes, then every candidate pair is tested on its triangles in
//! parallel. Only triangles inside the overlap of the two boxes take part, so
//! large elements stay cheap when they barely touch.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use web_time::Instant;

use glam::{Mat4, Vec3};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use sha2::{Digest, Sha256};

use super::classification::{ClassificationModel, ClassificationSummary, ClassificationSystem};
use super::freezone::{RunFrame, ZoneBox, covered, intersect, merge, subtract};
use super::geom::{
    Triangle, closest_point_on_triangle, point_in_mesh, triangle_aabb, triangle_intersection,
};
use super::ids::{Ids, check_ids, ids_path};
use super::index::BoxIndex;
use super::information::{
    InformationStandard, InformationSummary, ItemCoverage, ModelCoverage, ModelFacts, PartCoverage,
    builtin_standard, is_checked, merge_parts, tidy_parts,
};
use super::ruleset::{Between, Rule, RuleKind, Ruleset, RulesetInfo, Selector, Zone, ZoneSide};
use crate::{Aabb, IfcModel, ModelId};

/// A model taking part in a check, placed in the federation frame.
#[derive(Clone)]
pub struct CheckModel {
    pub id: ModelId,
    pub model: Arc<IfcModel>,
    pub transform: Mat4,
    /// Elements taking part, by index into `model.elements` (a working
    /// area); None means all.
    pub mask: Option<Arc<Vec<bool>>>,
}

impl CheckModel {
    /// Whether element `index` takes part in the check.
    pub fn includes(&self, index: usize) -> bool {
        self.mask
            .as_ref()
            .is_none_or(|m| m.get(index).copied().unwrap_or(true))
    }
}

/// One ruleset to run and the models it runs on.
#[derive(Clone)]
pub struct CheckJob {
    pub ruleset: Ruleset,
    pub models: Vec<ModelId>,
    /// Information rules: the level (LOD) per model. Models not listed use
    /// the standard's default level.
    pub levels: Vec<(ModelId, String)>,
    /// IDS documents by path, for information rules whose standard is
    /// `ids:<path>`.
    pub ids: Vec<(String, Arc<Ids>)>,
    /// Information standards the project has adapted; they replace the
    /// built-in standard with the same id.
    pub standards: Vec<Arc<InformationStandard>>,
    /// Information rules: the classification system the project uses. With
    /// one, the codes themselves are checked too; None leaves that out.
    pub classification: Option<Arc<ClassificationSystem>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FindingKind {
    /// Surfaces cross each other.
    Clash,
    /// One element lies completely inside the other.
    Inside,
    /// Closer than the required clearance.
    Clearance,
    /// The same element twice.
    Duplicate,
    /// Required information is missing on the element.
    MissingInformation,
    /// The element's classification code is not in the project's
    /// classification system or does not fit the element.
    Classification,
    /// A zone the element needs is blocked.
    FreeZone,
    /// Reported by a script rule.
    Script,
}

impl FindingKind {
    pub fn label(self) -> &'static str {
        match self {
            FindingKind::Clash => "Clash",
            FindingKind::Inside => "Inside",
            FindingKind::Clearance => "Clearance",
            FindingKind::Duplicate => "Duplicate",
            FindingKind::MissingInformation => "Missing information",
            FindingKind::Classification => "Classification",
            FindingKind::FreeZone => "Free zone",
            FindingKind::Script => "Script",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FindingElement {
    pub model: ModelId,
    pub express_id: u32,
    pub global_id: String,
    pub name: String,
    pub ifc_class: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// Stable across runs for the same rule and element pair (UUID format,
    /// so it can become a BCF topic guid).
    pub id: String,
    pub kind: FindingKind,
    pub a: FindingElement,
    pub b: FindingElement,
    /// Centre of the problem, federation frame.
    pub point: Vec3,
    /// Extent of the problem, federation frame.
    pub region: Aabb,
    /// Clash: estimated penetration depth. Clearance: actual distance.
    /// Duplicate: largest offset between the copies. Metres.
    /// Missing information: how many items are missing. Classification: how
    /// many things are wrong with the code.
    pub magnitude: f32,
    /// Missing information: the kind of building part, e.g. "Cable carriers".
    /// Classification: the problem alike findings share, e.g. "570 · not in
    /// the list".
    pub category: String,
    /// Missing information: names of the missing items. Classification, free
    /// zones and scripts: what is wrong, in lines.
    pub details: Vec<String>,
    /// Free zones: the blocked part of the zone as boxes (8 corners each,
    /// federation frame), for drawing.
    pub zones: Vec<[Vec3; 8]>,
}

impl Finding {
    /// The finding concerns one element (`a` and `b` are the same).
    pub fn is_single(&self) -> bool {
        self.a.model == self.b.model && self.a.express_id == self.b.express_id
    }
}

#[derive(Debug, Clone)]
pub struct RuleResult {
    pub rule: Rule,
    pub findings: Vec<Finding>,
    pub pairs_tested: usize,
    pub duration: Duration,
    /// Information rules: fill rate per building part.
    pub information: Option<InformationSummary>,
    /// Script rules: what the script printed, and errors.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RulesetResult {
    pub info: RulesetInfo,
    pub rules: Vec<RuleResult>,
    /// Models the ruleset ran on.
    pub models: Vec<ModelId>,
}

#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub rulesets: Vec<RulesetResult>,
    pub duration: Duration,
}

impl CheckReport {
    pub fn finding_count(&self) -> usize {
        self.rulesets
            .iter()
            .flat_map(|r| &r.rules)
            .map(|r| r.findings.len())
            .sum()
    }
}

/// An element ready for testing: its triangles in the federation frame.
pub(super) struct Prepared {
    pub(super) model: usize,
    pub(super) element: usize,
    pub(super) triangles: Arc<[Triangle]>,
    boxes: Vec<Aabb>,
    pub(super) bounds: Aabb,
}

impl Prepared {
    fn new(models: &[CheckModel], model: usize, element: usize) -> Option<Self> {
        let source = &models[model];
        let e = &source.model.elements[element];
        let mut triangles = Vec::new();
        for &mesh_index in &e.meshes {
            let mesh = &source.model.meshes[mesh_index];
            let world: Vec<Vec3> = mesh
                .positions
                .iter()
                .map(|p| source.transform.transform_point3(Vec3::from_array(*p)))
                .collect();
            for tri in mesh.indices.as_chunks::<3>().0 {
                let t = tri.map(|i| world[i as usize]);
                // Degenerate triangles add nothing and confuse the tests.
                if (t[1] - t[0]).cross(t[2] - t[0]).length_squared() > 1e-14 {
                    triangles.push(t);
                }
            }
        }
        if triangles.is_empty() {
            return None;
        }
        let boxes: Vec<Aabb> = triangles.iter().map(triangle_aabb).collect();
        let bounds = boxes.iter().fold(Aabb::EMPTY, |acc, b| acc.union(b));
        Some(Self {
            model,
            element,
            triangles: triangles.into(),
            boxes,
            bounds,
        })
    }
}

/// Elements on side a and side b of one rule, as (model index, element index).
type RuleGroups = (Vec<(usize, usize)>, Vec<(usize, usize)>);

/// Runs the jobs. `progress` receives values from 0 to 1.
pub fn run_check(
    models: &[CheckModel],
    jobs: &[CheckJob],
    progress: &(dyn Fn(f32) + Sync),
) -> CheckReport {
    let started = Instant::now();

    // Element groups per rule, by (model index, element index).
    let groups: Vec<Vec<RuleGroups>> = jobs
        .iter()
        .map(|job| {
            job.ruleset
                .rules
                .iter()
                .map(|rule| {
                    if rule.kind == RuleKind::Information {
                        return (Vec::new(), Vec::new());
                    }
                    let mut a = select(models, &job.models, &rule.a);
                    let mut b = match &rule.b {
                        Some(selector) => select(models, &job.models, selector),
                        // A zone must be free of everything; a script gets the
                        // whole model as its other group.
                        None if matches!(rule.kind, RuleKind::FreeZone | RuleKind::Script) => {
                            select(models, &job.models, &Selector::default())
                        }
                        None => a.clone(),
                    };
                    // The rule's exclusions leave elements out on both sides.
                    if !rule.exclude.is_empty() {
                        let kept = |&(m, e): &(usize, usize)| {
                            let model = &models[m].model;
                            !rule.excludes(model, &model.elements[e])
                        };
                        a.retain(kept);
                        b.retain(kept);
                    }
                    (a, b)
                })
                .collect()
        })
        .collect();

    // Prepare every element any rule needs, once.
    let needed: FxHashSet<(usize, usize)> = groups
        .iter()
        .flatten()
        .flat_map(|(a, b)| a.iter().chain(b.iter()).copied())
        .collect();
    let needed: Vec<(usize, usize)> = needed.into_iter().collect();
    let prepared: Arc<Vec<Prepared>> = Arc::new(
        needed
            .par_iter()
            .filter_map(|&(m, e)| Prepared::new(models, m, e))
            .collect(),
    );
    let index: FxHashMap<(usize, usize), usize> = prepared
        .iter()
        .enumerate()
        .map(|(i, p)| ((p.model, p.element), i))
        .collect();
    progress(0.1);

    let total_rules: usize = jobs
        .iter()
        .map(|j| j.ruleset.rules.len())
        .sum::<usize>()
        .max(1);
    let done = AtomicUsize::new(0);
    let mut report = CheckReport::default();
    for (job, job_groups) in jobs.iter().zip(groups) {
        let mut rules = Vec::new();
        for (rule, (a, b)) in job.ruleset.rules.iter().zip(job_groups) {
            let rule_started = Instant::now();
            if rule.kind == RuleKind::Information {
                let (findings, summary, checked) =
                    check_information(models, job, rule, &job.ruleset.ruleset.id);
                rules.push(RuleResult {
                    rule: rule.clone(),
                    findings,
                    pairs_tested: checked,
                    duration: rule_started.elapsed(),
                    information: Some(summary),
                    notes: Vec::new(),
                });
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress(0.1 + 0.9 * n as f32 / total_rules as f32);
                continue;
            }
            let resolve = |list: &[(usize, usize)]| -> Vec<usize> {
                list.iter()
                    .filter_map(|key| index.get(key).copied())
                    .collect()
            };
            let (a, b) = (resolve(&a), resolve(&b));
            if matches!(rule.kind, RuleKind::FreeZone | RuleKind::Script) {
                let ruleset_id = &job.ruleset.ruleset.id;
                let (mut findings, notes) = match (rule.kind, &rule.zone) {
                    (RuleKind::FreeZone, Some(zone)) => (
                        check_free_zone(&prepared, models, rule, zone, &a, &b, ruleset_id),
                        Vec::new(),
                    ),
                    (RuleKind::Script, _) => {
                        super::script::run(&prepared, models, rule, &a, &b, ruleset_id)
                    }
                    _ => (Vec::new(), Vec::new()),
                };
                findings.sort_by(|x, y| y.magnitude.total_cmp(&x.magnitude));
                rules.push(RuleResult {
                    rule: rule.clone(),
                    findings,
                    pairs_tested: a.len(),
                    duration: rule_started.elapsed(),
                    information: None,
                    notes,
                });
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress(0.1 + 0.9 * n as f32 / total_rules as f32);
                continue;
            }
            let pairs = candidate_pairs(&prepared, models, rule, &a, &b, rule.b.is_none());
            let findings: Vec<Finding> = pairs
                .par_iter()
                .filter_map(|&(i, j)| {
                    test_pair(
                        &prepared[i],
                        &prepared[j],
                        models,
                        rule,
                        &job.ruleset.ruleset.id,
                    )
                })
                .collect();
            let mut findings = findings;
            findings.sort_by(|x, y| y.magnitude.total_cmp(&x.magnitude));
            rules.push(RuleResult {
                rule: rule.clone(),
                findings,
                pairs_tested: pairs.len(),
                duration: rule_started.elapsed(),
                information: None,
                notes: Vec::new(),
            });
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            progress(0.1 + 0.9 * n as f32 / total_rules as f32);
        }
        report.rulesets.push(RulesetResult {
            info: job.ruleset.ruleset.clone(),
            rules,
            models: job.models.clone(),
        });
    }
    report.duration = started.elapsed();
    report
}

const SPATIAL_CLASSES: &[&str] = &[
    "IfcProject",
    "IfcSite",
    "IfcBuilding",
    "IfcBuildingStorey",
    "IfcSpatialZone",
];

fn select(models: &[CheckModel], scope: &[ModelId], selector: &Selector) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (m, check_model) in models.iter().enumerate() {
        if !scope.contains(&check_model.id) {
            continue;
        }
        let model = &check_model.model;
        for (e, element) in model.elements.iter().enumerate() {
            if !check_model.includes(e) {
                continue;
            }
            // Sites, buildings and storeys sometimes carry marker geometry; they
            // are not built things and only take part when asked for by name.
            let spatial = SPATIAL_CLASSES
                .iter()
                .any(|c| element.ifc_class.eq_ignore_ascii_case(c));
            if spatial
                && !selector
                    .classes
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&element.ifc_class))
            {
                continue;
            }
            if element.has_geometry() && selector.matches(model, element) {
                out.push((m, e));
            }
        }
    }
    out
}

/// Pairs whose boxes overlap (grown by the clearance), after the rule's
/// filters. With `symmetric` each unordered pair appears once.
fn candidate_pairs(
    prepared: &[Prepared],
    models: &[CheckModel],
    rule: &Rule,
    a: &[usize],
    b: &[usize],
    symmetric: bool,
) -> Vec<(usize, usize)> {
    let margin = match rule.kind {
        RuleKind::Clearance => rule.clearance_mm / 1000.0,
        RuleKind::Duplicates => rule.tolerance_mm / 1000.0,
        RuleKind::Clash | RuleKind::Information | RuleKind::FreeZone | RuleKind::Script => 0.0,
    };
    let mut sorted_b: Vec<usize> = b.to_vec();
    sorted_b.sort_by(|x, y| {
        prepared[*x]
            .bounds
            .min
            .x
            .total_cmp(&prepared[*y].bounds.min.x)
    });
    let starts: Vec<f32> = sorted_b.iter().map(|i| prepared[*i].bounds.min.x).collect();
    let widest = sorted_b
        .iter()
        .map(|i| prepared[*i].bounds.size().x)
        .fold(0.0f32, f32::max);

    let mut seen = FxHashSet::default();
    let mut pairs = Vec::new();
    for &i in a {
        let pa = &prepared[i];
        let grown = Aabb {
            min: pa.bounds.min - Vec3::splat(margin),
            max: pa.bounds.max + Vec3::splat(margin),
        };
        let from = starts.partition_point(|x| *x < grown.min.x - widest);
        for (&j, &start) in sorted_b[from..].iter().zip(&starts[from..]) {
            if start > grown.max.x {
                break;
            }
            if i == j || !grown.intersects(&prepared[j].bounds) {
                continue;
            }
            if !pair_allowed(pa, &prepared[j], models, rule) {
                continue;
            }
            // Each unordered pair once; keep the a-b order when the groups differ.
            if seen.insert((i.min(j), i.max(j))) {
                pairs.push(if symmetric {
                    (i.min(j), i.max(j))
                } else {
                    (i, j)
                });
            }
        }
    }
    pairs
}

fn pair_allowed(a: &Prepared, b: &Prepared, models: &[CheckModel], rule: &Rule) -> bool {
    let same_model = a.model == b.model;
    match rule.between {
        Between::DifferentModels if same_model => return false,
        Between::SameModel if !same_model => return false,
        _ => {}
    }
    !same_assembly(a, b, models)
}

/// Parts touch their assembly and each other by design.
fn same_assembly(a: &Prepared, b: &Prepared, models: &[CheckModel]) -> bool {
    if a.model != b.model {
        return false;
    }
    let elements = &models[a.model].model.elements;
    let (ea, eb) = (&elements[a.element], &elements[b.element]);
    ea.parent == Some(eb.express_id)
        || eb.parent == Some(ea.express_id)
        || (ea.parent.is_some() && ea.parent == eb.parent)
}

fn test_pair(
    a: &Prepared,
    b: &Prepared,
    models: &[CheckModel],
    rule: &Rule,
    ruleset_id: &str,
) -> Option<Finding> {
    let (kind, point, region, magnitude) = match rule.kind {
        RuleKind::Clash => {
            let found = clash(a, b, rule.tolerance_mm / 1000.0)?;
            if fitted_joint(a, b, models, found.1) {
                return None;
            }
            found
        }
        RuleKind::Clearance => clearance(a, b, rule.clearance_mm / 1000.0)?,
        RuleKind::Duplicates => duplicate(a, b, rule.tolerance_mm / 1000.0)?,
        // Checked per element in their own functions.
        RuleKind::Information | RuleKind::FreeZone | RuleKind::Script => return None,
    };
    let (ea, eb) = (finding_element(models, a), finding_element(models, b));
    Some(Finding {
        id: finding_id(ruleset_id, &rule.id, &ea.global_id, &eb.global_id),
        kind,
        a: ea,
        b: eb,
        point,
        region,
        magnitude,
        category: String::new(),
        details: Vec::new(),
        zones: Vec::new(),
    })
}

pub(super) fn finding_element(models: &[CheckModel], p: &Prepared) -> FindingElement {
    let model = &models[p.model];
    let e = &model.model.elements[p.element];
    FindingElement {
        model: model.id,
        express_id: e.express_id,
        global_id: e.global_id.clone(),
        name: e.name.clone(),
        ifc_class: e.ifc_class.clone(),
    }
}

/// Classes that are never in the way: they are not built things.
const NOT_IN_THE_WAY: &[&str] = &[
    "IfcSpace",
    "IfcOpeningElement",
    "IfcOpeningStandardCase",
    "IfcVirtualElement",
    "IfcAnnotation",
    "IfcGrid",
    "IfcSpatialZone",
    "IfcZone",
];

/// Elements of `others` that may block the zones of `subject`, with the
/// stretches each blocks. Parts of the same assembly never block each other.
pub(super) fn blocked_stretches(
    prepared: &[Prepared],
    models: &[CheckModel],
    subject: usize,
    zone: &ZoneBox,
    others: &[usize],
) -> Vec<(usize, Vec<[f32; 2]>)> {
    let bounds = zone.bounds();
    let mut out = Vec::new();
    for &j in others {
        let blocker = &prepared[j];
        if j == subject || !blocker.bounds.intersects(&bounds) {
            continue;
        }
        let element = &models[blocker.model].model.elements[blocker.element];
        if NOT_IN_THE_WAY
            .iter()
            .any(|c| element.ifc_class.eq_ignore_ascii_case(c))
            || same_assembly(&prepared[subject], blocker, models)
        {
            continue;
        }
        let mut hits = Vec::new();
        zone.blocked_by(&blocker.triangles, &blocker.bounds, &mut hits);
        if hits.is_empty() || connected(&prepared[subject], blocker, models) {
            continue;
        }
        // Where the blocker goes through the element itself (a tray through
        // a wall, a beam through a duct) it is a crossing, not something
        // beside, above or below it: those stretches do not count.
        let mut crossing = Vec::new();
        zone.core()
            .blocked_by(&blocker.triangles, &blocker.bounds, &mut crossing);
        let crossing: Vec<[f32; 2]> = merge(crossing, 0.01)
            .into_iter()
            .map(|s| [s[0] - CROSSING_MARGIN, s[1] + CROSSING_MARGIN])
            .collect();
        let left = subtract(&merge(hits, 0.01), &crossing);
        if !left.is_empty() {
            out.push((j, left));
        }
    }
    out
}

/// Blocked stretches per zone and blocker. For a pair of opposite zones
/// (both sides, both faces) an element that blocks both on the same stretch
/// surrounds the element: the edges of the hole it passes through, as where
/// a tray goes through an opening in a wall. That is a crossing too.
pub(super) fn blocked_zones(
    prepared: &[Prepared],
    models: &[CheckModel],
    subject: usize,
    zones: &[ZoneBox],
    others: &[usize],
) -> Vec<Vec<(usize, Vec<[f32; 2]>)>> {
    let mut per_zone: Vec<Vec<(usize, Vec<[f32; 2]>)>> = zones
        .iter()
        .map(|z| blocked_stretches(prepared, models, subject, z, others))
        .collect();
    if let [first, second] = per_zone.as_mut_slice() {
        for (j, a) in first.iter_mut() {
            let Some((_, b)) = second.iter_mut().find(|(k, _)| k == j) else {
                continue;
            };
            let around: Vec<[f32; 2]> = intersect(a, b)
                .into_iter()
                .map(|s| [s[0] - CROSSING_MARGIN, s[1] + CROSSING_MARGIN])
                .collect();
            if around.is_empty() {
                continue;
            }
            *a = subtract(a, &around);
            *b = subtract(b, &around);
        }
        first.retain(|(_, s)| !s.is_empty());
        second.retain(|(_, s)| !s.is_empty());
    }
    per_zone
}

/// Installation parts of one model that overlap because they are joined: a
/// fitting's spigot pushed into a duct, a saddle on its side, a terminal or
/// damper set into it. They belong to the same system, or overlap where one
/// of them ends. That is how they are built, not a clash.
fn fitted_joint(a: &Prepared, b: &Prepared, models: &[CheckModel], at: Vec3) -> bool {
    if a.model != b.model {
        return false;
    }
    let model = &models[a.model].model;
    let is = |p: &Prepared, class: &str| {
        let e = &model.elements[p.element];
        [e.ifc_class.as_str(), e.occurrence_class()]
            .iter()
            .any(|c| super::ruleset::is_subtype(&model.schema, c, class))
    };
    let installation = "IfcDistributionFlowElement";
    if !is(a, installation) || !is(b, installation) {
        return false;
    }
    // Two straight runs of one system crossing each other still clash; a
    // fitting, terminal or damper on the run does not.
    let (ea, eb) = (&model.elements[a.element], &model.elements[b.element]);
    let same_system = ea.systems.iter().any(|s| eb.systems.contains(s));
    if same_system && !(is(a, "IfcFlowSegment") && is(b, "IfcFlowSegment")) {
        return true;
    }
    let near_end = |p: &Prepared| {
        RunFrame::of(&p.triangles).is_some_and(|f| {
            let reach = (f.length() * 0.25).clamp(0.05, 0.2);
            let t = (at - f.origin).dot(f.axis);
            t < f.along[0] + reach || t > f.along[1] - reach
        })
    };
    near_end(a) || near_end(b)
}

/// Segments and fittings that touch the element continue its run (a bend,
/// a riser, the next segment); they are part of it, not in its way.
pub(super) fn connected(subject: &Prepared, other: &Prepared, models: &[CheckModel]) -> bool {
    if subject.model != other.model {
        return false;
    }
    let model = &models[other.model].model;
    let element = &model.elements[other.element];
    let is_run_part = |class: &str| {
        ["IfcFlowSegment", "IfcFlowFitting"]
            .iter()
            .any(|p| super::ruleset::is_subtype(&model.schema, class, p))
    };
    (is_run_part(&element.ifc_class) || is_run_part(element.occurrence_class()))
        && distance(subject, other, 0.005).is_some()
}

/// A crossing also frees the zone this far on each side of it, metres, so
/// the faces of a wall the element passes through do not count.
const CROSSING_MARGIN: f32 = 0.02;

/// Shortest blocked stretch worth reporting, metres; anything shorter is a
/// touch at a joint.
const MIN_STRETCH: f32 = 0.01;

/// Free zone rule: for each element of `a`, the zone beside, above or below
/// it along its run must be free of `b`, apart from interruptions up to
/// `max_blocked_mm`; and where blocked, `min_free_mm` must stay free.
fn check_free_zone(
    prepared: &[Prepared],
    models: &[CheckModel],
    rule: &Rule,
    zone: &Zone,
    a: &[usize],
    b: &[usize],
    ruleset_id: &str,
) -> Vec<Finding> {
    let allowed = zone.max_blocked_mm / 1000.0;
    let min_free = zone.min_free_mm / 1000.0;
    // Without `[rule.b]` that is every element of every model.
    let index = BoxIndex::new(prepared, b);
    a.par_iter()
        .flat_map_iter(|&i| {
            let mut findings = Vec::new();
            let Some(frame) = RunFrame::of(&prepared[i].triangles) else {
                return findings;
            };
            if !frame.matches(zone.direction) {
                return findings;
            }
            let checks = [
                (zone.depth_mm / 1000.0, allowed, false),
                (min_free, 0.0, true),
            ];
            for (depth, allowed, is_minimum) in checks {
                if depth <= 0.0 {
                    continue;
                }
                let zones = ZoneBox::around(&frame, zone.side, depth);
                let near = index.near(&zones_bounds(&zones));
                for problem in zone_problems(prepared, models, i, &zones, zone.side, &near) {
                    let (stretch, _, _) = &problem;
                    if stretch[1] - stretch[0] <= allowed + MIN_STRETCH {
                        continue;
                    }
                    let text = zone_text(zone, &frame, *stretch, is_minimum);
                    findings.push(zone_finding(
                        prepared, models, rule, ruleset_id, i, problem, text, is_minimum,
                    ));
                }
            }
            findings
        })
        .collect()
}

/// The box around all of `zones`.
pub(super) fn zones_bounds(zones: &[ZoneBox]) -> Aabb {
    zones
        .iter()
        .fold(Aabb::EMPTY, |acc, z| acc.union(&z.bounds()))
}

/// Lines describing a blocked stretch of a free zone.
fn zone_text(zone: &Zone, frame: &RunFrame, stretch: [f32; 2], is_minimum: bool) -> Vec<String> {
    let length = stretch[1] - stretch[0];
    let place = match zone.side {
        ZoneSide::Above => "above",
        ZoneSide::Below => "below",
        ZoneSide::BothSides => "beside",
        ZoneSide::OneSide => "on either side",
        ZoneSide::OneFace => "in front",
    };
    let from = stretch[0] - frame.along[0];
    let to = stretch[1] - frame.along[0];
    let first = if is_minimum {
        format!(
            "Less than {:.0} mm free {place} over {:.2} m",
            zone.min_free_mm, length
        )
    } else if zone.max_blocked_mm > 0.0 {
        format!(
            "{:.0} mm {place} is blocked over {:.2} m (allowed {:.2} m)",
            zone.depth_mm,
            length,
            zone.max_blocked_mm / 1000.0
        )
    } else {
        format!(
            "{:.0} mm {place} is blocked over {:.2} m",
            zone.depth_mm, length
        )
    };
    vec![
        first,
        format!(
            "From {from:.2} m to {to:.2} m along the element ({:.2} m long)",
            frame.length()
        ),
    ]
}

/// A finding for one blocked stretch; the element blocking most of it is
/// the other side of the finding.
#[allow(clippy::too_many_arguments)]
fn zone_finding(
    prepared: &[Prepared],
    models: &[CheckModel],
    rule: &Rule,
    ruleset_id: &str,
    subject: usize,
    problem: ZoneProblem,
    details: Vec<String>,
    is_minimum: bool,
) -> Finding {
    let (stretch, blockers, boxes) = problem;
    let main = blockers
        .iter()
        .map(|(j, s)| (*j, covered(stretch, s)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map_or(subject, |(j, _)| j);
    let a = finding_element(models, &prepared[subject]);
    let b = finding_element(models, &prepared[main]);
    let zones: Vec<[Vec3; 8]> = boxes.iter().map(ZoneBox::corners).collect();
    let region = zones.iter().flatten().fold(Aabb::EMPTY, |mut acc, p| {
        acc.expand(*p);
        acc
    });
    let tag = format!(
        "{}{}@{:.1}",
        b.global_id,
        if is_minimum { "!min" } else { "" },
        stretch[0] - boxes.first().map_or(0.0, |z| z.frame.along[0])
    );
    Finding {
        id: finding_id(ruleset_id, &rule.id, &a.global_id, &tag),
        kind: FindingKind::FreeZone,
        a,
        b,
        point: region.center(),
        region,
        magnitude: stretch[1] - stretch[0],
        category: format!(
            "{} {:.0} mm",
            rule.zone.map_or("", |z| z.side.label()),
            rule.zone.map_or(0.0, |z| if is_minimum {
                z.min_free_mm
            } else {
                z.depth_mm
            })
        ),
        details,
        zones,
    }
}

type ZoneProblem = ([f32; 2], Vec<(usize, Vec<[f32; 2]>)>, Vec<ZoneBox>);

/// Blocked stretches of the zones, with who blocks them and the zone boxes
/// to draw. For "one side" and "one face" a stretch counts only where all
/// alternatives are blocked; otherwise each zone counts on its own.
fn zone_problems(
    prepared: &[Prepared],
    models: &[CheckModel],
    subject: usize,
    zones: &[ZoneBox],
    side: ZoneSide,
    others: &[usize],
) -> Vec<ZoneProblem> {
    let per_zone = blocked_zones(prepared, models, subject, zones, others);
    let union = |list: &Vec<(usize, Vec<[f32; 2]>)>| {
        merge(
            list.iter().flat_map(|(_, s)| s.iter().copied()).collect(),
            0.02,
        )
    };
    let mut out = Vec::new();
    if matches!(side, ZoneSide::OneSide | ZoneSide::OneFace) {
        let mut both = union(&per_zone[0]);
        for list in &per_zone[1..] {
            both = intersect(&both, &union(list));
        }
        let blockers: Vec<(usize, Vec<[f32; 2]>)> = per_zone.concat();
        for stretch in merge(both, 0.02) {
            let boxes = zones
                .iter()
                .map(|z| z.stretch(stretch[0], stretch[1]))
                .collect();
            out.push((stretch, blockers.clone(), boxes));
        }
    } else {
        for (z, list) in zones.iter().zip(&per_zone) {
            for stretch in union(list) {
                out.push((
                    stretch,
                    list.clone(),
                    vec![z.stretch(stretch[0], stretch[1])],
                ));
            }
        }
    }
    out
}

/// Checks every element in the job's models against the rule's information
/// standard. Returns the findings, the fill rate and the elements checked.
fn check_information(
    models: &[CheckModel],
    job: &CheckJob,
    rule: &Rule,
    ruleset_id: &str,
) -> (Vec<Finding>, InformationSummary, usize) {
    if let Some(path) = ids_path(&rule.standard) {
        return match job.ids.iter().find(|(p, _)| p == path) {
            Some((_, ids)) => check_ids(ids, models, job, rule, ruleset_id),
            None => {
                let summary = InformationSummary {
                    standard: path.to_owned(),
                    notes: vec![format!("The IDS file {path} is not available.")],
                    ..InformationSummary::default()
                };
                (Vec::new(), summary, 0)
            }
        };
    }
    let adapted = job
        .standards
        .iter()
        .find(|s| s.standard.id == rule.standard);
    // With a classification system chosen, the classification code and the
    // type id are read where that system keeps them. A standard the job
    // brings is taken as it is: whoever adapted it built on the same.
    let narrowed;
    let standard = match (adapted, builtin_standard(&rule.standard)) {
        (Some(adapted), _) => adapted.as_ref(),
        (None, Some(builtin)) => match &job.classification {
            Some(system) => {
                narrowed = system.applied_to(builtin);
                &narrowed
            }
            None => builtin,
        },
        (None, None) => return (Vec::new(), InformationSummary::default(), 0),
    };
    let mut summary = InformationSummary {
        standard: standard.standard.name.clone(),
        ..InformationSummary::default()
    };
    let mut findings = Vec::new();
    let mut checked = 0;
    for check_model in models.iter().filter(|m| job.models.contains(&m.id)) {
        let model = &check_model.model;
        let level = job
            .levels
            .iter()
            .find(|(id, _)| *id == check_model.id)
            .map(|(_, l)| l.as_str())
            .filter(|l| standard.standard.levels.iter().any(|x| x == l))
            .unwrap_or(&standard.standard.default_level);
        let facts = ModelFacts::new(model);
        let mut model_parts: Vec<PartCoverage> = Vec::new();
        // (element index, part index, required item indices, where each was found)
        type Outcome = (usize, usize, Vec<usize>, Vec<Option<String>>);
        let results: Vec<Outcome> = model
            .elements
            .par_iter()
            .enumerate()
            .filter_map(|(e, element)| {
                // Parts of assemblies follow their assembly; spatial nodes are no parts.
                if !check_model.includes(e)
                    || !is_checked(element)
                    || SPATIAL_CLASSES
                        .iter()
                        .any(|c| element.ifc_class.eq_ignore_ascii_case(c))
                    || !rule.a.matches(model, element)
                {
                    return None;
                }
                let p = standard
                    .parts
                    .iter()
                    .position(|p| p.applies.iter().any(|s| s.matches(model, element)))?;
                let part = &standard.parts[p];
                let required: Vec<usize> = part
                    .levels
                    .get(level)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| standard.items.iter().position(|i| &i.id == id))
                    .collect();
                let found = required
                    .iter()
                    .map(|&i| standard.found(part, &standard.items[i], model, &facts, element))
                    .collect();
                Some((e, p, required, found))
            })
            .collect();
        checked += results.len();

        for (e, p, required, found) in results {
            let part = &standard.parts[p];
            // Items the project accepts as missing raise no finding.
            let missing: Vec<usize> = required
                .iter()
                .zip(&found)
                .filter(|(i, f)| f.is_none() && !standard.accepted(part, &standard.items[**i]))
                .map(|(&i, _)| i)
                .collect();
            let coverage = match model_parts.iter().position(|c| c.part == part.id) {
                Some(i) => &mut model_parts[i],
                None => {
                    model_parts.push(PartCoverage {
                        part: part.id.clone(),
                        name: part.name.clone(),
                        elements: 0,
                        complete: 0,
                        values: 0,
                        filled: 0,
                        items: Vec::new(),
                    });
                    model_parts.last_mut().expect("just pushed")
                }
            };
            coverage.elements += 1;
            if missing.is_empty() {
                coverage.complete += 1;
            }
            for (&i, where_found) in required.iter().zip(&found) {
                let item = &standard.items[i];
                let accepted = standard.accepted(part, item);
                let row = match coverage.items.iter().position(|c| c.item == item.id) {
                    Some(r) => &mut coverage.items[r],
                    None => {
                        coverage.items.push(ItemCoverage {
                            item: item.id.clone(),
                            name: item.name.clone(),
                            required: 0,
                            present: 0,
                            accepted,
                            found_in: Vec::new(),
                        });
                        coverage.items.last_mut().expect("just pushed")
                    }
                };
                row.required += 1;
                coverage.values += 1;
                if where_found.is_some() || accepted {
                    coverage.filled += 1;
                }
                if let Some(place) = where_found {
                    row.present += 1;
                    match row.found_in.iter_mut().find(|(p, _)| p == place) {
                        Some((_, n)) => *n += 1,
                        None => row.found_in.push((place.clone(), 1)),
                    }
                }
            }
            if missing.is_empty() {
                continue;
            }

            let element = &model.elements[e];
            let Some((found, region)) = single_element(check_model, element) else {
                continue;
            };
            findings.push(Finding {
                id: finding_id(ruleset_id, &rule.id, &element.global_id, &element.global_id),
                kind: FindingKind::MissingInformation,
                a: found.clone(),
                b: found,
                point: region.center(),
                region,
                magnitude: missing.len() as f32,
                category: part.name.clone(),
                details: missing
                    .iter()
                    .map(|&i| standard.items[i].name.clone())
                    .collect(),
                zones: Vec::new(),
            });
        }
        merge_parts(&mut summary.parts, &model_parts);
        summary.models.push(ModelCoverage {
            model: check_model.id,
            name: model.short_name.clone(),
            parts: model_parts,
        });
    }
    // Keep the standard's order of parts.
    let order = |id: &str| standard.parts.iter().position(|p| p.id == id);
    tidy_parts(&mut summary.parts, order);
    for model in &mut summary.models {
        tidy_parts(&mut model.parts, order);
    }
    // The codes themselves, apart from whether they are there.
    // A system without a list only decides where the code is read.
    if let Some(system) = job.classification.as_ref().filter(|s| s.checks_codes()) {
        let (wrong, classification) =
            check_classification(models, job, rule, ruleset_id, system, standard);
        findings.extend(wrong);
        summary.classification = Some(classification);
    }
    (findings, summary, checked)
}

/// The element of a finding about one element, and the finding's extent in
/// the federation frame: the element with its parts. None when it has no
/// extent to show.
fn single_element(
    check_model: &CheckModel,
    element: &crate::Element,
) -> Option<(FindingElement, Aabb)> {
    let model = &check_model.model;
    let mut bounds = element.bounds;
    for part_id in &element.parts {
        if let Some(child) = model.element(*part_id) {
            bounds = bounds.union(&child.bounds);
        }
    }
    if bounds.is_empty() {
        return None;
    }
    let region = bounds.transformed(&check_model.transform.as_dmat4());
    let found = FindingElement {
        model: check_model.id,
        express_id: element.express_id,
        global_id: element.global_id.clone(),
        name: element.name.clone(),
        ifc_class: element.ifc_class.clone(),
    };
    Some((found, region))
}

/// Checks the classification codes in the job's models against the
/// project's system: the code is in the list and fits the element. Elements
/// without a code of the system are counted, not reported; whether a code
/// is there is the information rule's own matter.
fn check_classification(
    models: &[CheckModel],
    job: &CheckJob,
    rule: &Rule,
    ruleset_id: &str,
    system: &ClassificationSystem,
    standard: &InformationStandard,
) -> (Vec<Finding>, ClassificationSummary) {
    let mut summary = ClassificationSummary {
        info: system.info.clone(),
        models: Vec::new(),
    };
    let mut findings = Vec::new();
    // Tells the finding from the missing information finding of the same
    // rule and element.
    let rule_id = format!("{}/classification", rule.id);
    for check_model in models.iter().filter(|m| job.models.contains(&m.id)) {
        let model = &check_model.model;
        let facts = ModelFacts::new(model);
        let judged: Vec<_> = model
            .elements
            .par_iter()
            .enumerate()
            .filter_map(|(e, element)| {
                // The same elements as the information check, less those
                // that carry no code (spaces, openings).
                if !check_model.includes(e)
                    || !is_checked(element)
                    || SPATIAL_CLASSES
                        .iter()
                        .any(|c| element.ifc_class.eq_ignore_ascii_case(c))
                    || !rule.a.matches(model, element)
                    || !system.checks(model, element)
                {
                    return None;
                }
                // The code is read where the information rule reads it.
                Some((e, system.judge(Some(standard), model, &facts, element)))
            })
            .collect();
        let mut row = ClassificationModel {
            model: check_model.id,
            name: model.short_name.clone(),
            elements: 0,
            coded: 0,
            valid: 0,
            problems: Vec::new(),
            found_in: Vec::new(),
        };
        for (e, judgement) in &judged {
            row.count(judgement.as_ref());
            let Some(judgement) = judgement else {
                continue;
            };
            let Some(first) = judgement.problems.first() else {
                continue;
            };
            let element = &model.elements[*e];
            let Some((found, region)) = single_element(check_model, element) else {
                continue;
            };
            // A line per problem, then the help to put it right.
            let mut details: Vec<String> = judgement
                .problems
                .iter()
                .flat_map(|p| std::iter::once(&p.detail).chain(&p.hint))
                .cloned()
                .collect();
            details.push(format!("The code is read from {}.", judgement.place));
            findings.push(Finding {
                id: finding_id(ruleset_id, &rule_id, &element.global_id, &element.global_id),
                kind: FindingKind::Classification,
                a: found.clone(),
                b: found,
                point: region.center(),
                region,
                magnitude: judgement.problems.len() as f32,
                category: first.label.clone(),
                details,
                zones: Vec::new(),
            });
        }
        row.tidy();
        summary.models.push(row);
    }
    (findings, summary)
}

/// UUID-formatted hash of the rule and the (unordered) element pair.
pub fn finding_id(ruleset: &str, rule: &str, guid_a: &str, guid_b: &str) -> String {
    let (x, y) = if guid_a <= guid_b {
        (guid_a, guid_b)
    } else {
        (guid_b, guid_a)
    };
    let hash = Sha256::digest(format!("{ruleset}\n{rule}\n{x}\n{y}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50; // version 5 style
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn overlap(a: &Aabb, b: &Aabb) -> Option<Aabb> {
    let o = Aabb {
        min: a.min.max(b.min),
        max: a.max.min(b.max),
    };
    (!o.is_empty()).then_some(o)
}

fn grow(b: &Aabb, by: f32) -> Aabb {
    Aabb {
        min: b.min - Vec3::splat(by),
        max: b.max + Vec3::splat(by),
    }
}

/// Indices of the triangles whose boxes reach into `region`.
fn triangles_in(p: &Prepared, region: &Aabb) -> Vec<usize> {
    (0..p.triangles.len())
        .filter(|&i| p.boxes[i].intersects(region))
        .collect()
}

type Detection = (FindingKind, Vec3, Aabb, f32);

fn clash(a: &Prepared, b: &Prepared, tolerance: f32) -> Option<Detection> {
    let region = grow(&overlap(&a.bounds, &b.bounds)?, 1e-4);
    let ta = triangles_in(a, &region);
    let tb = triangles_in(b, &region);

    let mut points = Vec::new();
    let mut normals: Vec<Vec3> = Vec::new();
    for &i in &ta {
        for &j in &tb {
            if !a.boxes[i].intersects(&b.boxes[j]) {
                continue;
            }
            if triangle_intersection(&a.triangles[i], &b.triangles[j], &mut points) {
                for t in [&a.triangles[i], &b.triangles[j]] {
                    let n = (t[1] - t[0]).cross(t[2] - t[0]).normalize_or_zero();
                    if normals.len() < 32 && !normals.iter().any(|m| m.dot(n).abs() > 0.999) {
                        normals.push(n);
                    }
                }
            }
        }
    }

    if points.is_empty() {
        return containment(a, b).or_else(|| containment(b, a));
    }

    // The intersection points lie on both surfaces. Their spread across the
    // faces involved estimates how deep the elements overlap: a pipe through
    // a slab spreads over the slab thickness, two walls that merely meet
    // spread over almost nothing.
    let spread = normals
        .iter()
        .map(|n| {
            let (lo, hi) = points.iter().fold((f32::MAX, f32::MIN), |(lo, hi), p| {
                let d = p.dot(*n);
                (lo.min(d), hi.max(d))
            });
            hi - lo
        })
        .fold(f32::MAX, f32::min);
    let depth = spread
        .max(vertex_penetration(a, b, &region))
        .max(vertex_penetration(b, a, &region));
    // Touching surfaces give points with no depth at all.
    if depth <= tolerance.max(1e-4) {
        return None;
    }
    let found = Aabb::from_points(points);
    Some((FindingKind::Clash, found.center(), found, depth))
}

/// How far vertices of `a` reach into `b`, for the vertices within `region`.
fn vertex_penetration(a: &Prepared, b: &Prepared, region: &Aabb) -> f32 {
    const MAX_VERTICES: usize = 128;
    let mut depth = 0.0f32;
    let mut tested = 0;
    for t in a.triangles.iter() {
        for &v in t {
            if tested >= MAX_VERTICES {
                return depth;
            }
            if v.cmplt(region.min).any() || v.cmpgt(region.max).any() {
                continue;
            }
            tested += 1;
            if point_in_mesh(v, &b.triangles) {
                let distance = b
                    .triangles
                    .iter()
                    .map(|t| closest_point_on_triangle(v, t).distance(v))
                    .fold(f32::MAX, f32::min);
                depth = depth.max(distance);
            }
        }
    }
    depth
}

/// `inner` lies completely inside `outer` without the surfaces crossing.
fn containment(inner: &Prepared, outer: &Prepared) -> Option<Detection> {
    let inside_box = inner.bounds.min.cmpge(outer.bounds.min).all()
        && inner.bounds.max.cmple(outer.bounds.max).all();
    if !inside_box || !point_in_mesh(inner.triangles[0][0], &outer.triangles) {
        return None;
    }
    Some((
        FindingKind::Inside,
        inner.bounds.center(),
        inner.bounds,
        inner.bounds.size().min_element(),
    ))
}

/// The shortest distance between two elements, if less than `limit` metres.
pub(super) fn distance(a: &Prepared, b: &Prepared, limit: f32) -> Option<f32> {
    clearance(a, b, limit).map(|(_, _, _, d)| d)
}

fn clearance(a: &Prepared, b: &Prepared, required: f32) -> Option<Detection> {
    let (p, q, best) = closest_points(a, b, required)?;
    let region = Aabb::from_points([p, q]);
    Some((FindingKind::Clearance, (p + q) * 0.5, region, best))
}

/// The closest points on `a` and on `b` and their distance, if less than
/// `limit` metres.
fn closest_points(a: &Prepared, b: &Prepared, limit: f32) -> Option<(Vec3, Vec3, f32)> {
    // Surfaces that cross, or one element inside the other, are 0 apart:
    // the vertices alone would miss a pipe through a slab.
    if let Some(p) = crossing(a, b) {
        return Some((p, p, 0.0));
    }
    let near_a = triangles_in(a, &grow(&b.bounds, limit));
    let near_b = triangles_in(b, &grow(&a.bounds, limit));
    if near_a.is_empty() || near_b.is_empty() {
        return None;
    }
    let mut best = limit;
    // (point on `from`, point on `to`), as found.
    let mut closest: Option<(Vec3, Vec3, bool)> = None;
    let probe = |from: &Prepared,
                 from_tris: &[usize],
                 to: &Prepared,
                 to_tris: &[usize],
                 swapped: bool,
                 best: &mut f32,
                 closest: &mut Option<(Vec3, Vec3, bool)>| {
        for &i in from_tris {
            for &v in &from.triangles[i] {
                for &j in to_tris {
                    if !grow(&to.boxes[j], *best).contains_point(v) {
                        continue;
                    }
                    let p = closest_point_on_triangle(v, &to.triangles[j]);
                    let d = p.distance(v);
                    if d < *best {
                        *best = d;
                        *closest = Some((v, p, swapped));
                    }
                }
            }
        }
    };
    probe(a, &near_a, b, &near_b, false, &mut best, &mut closest);
    probe(b, &near_b, a, &near_a, true, &mut best, &mut closest);
    let (from, to, swapped) = closest?;
    Some(if swapped {
        (to, from, best)
    } else {
        (from, to, best)
    })
}

/// A point where the surfaces of `a` and `b` cross, or inside both when
/// one lies within the other.
fn crossing(a: &Prepared, b: &Prepared) -> Option<Vec3> {
    let region = grow(&overlap(&a.bounds, &b.bounds)?, 1e-4);
    let ta = triangles_in(a, &region);
    let tb = triangles_in(b, &region);
    let mut points = Vec::new();
    for &i in &ta {
        for &j in &tb {
            if a.boxes[i].intersects(&b.boxes[j])
                && triangle_intersection(&a.triangles[i], &b.triangles[j], &mut points)
            {
                return points.first().copied();
            }
        }
    }
    containment(a, b)
        .or_else(|| containment(b, a))
        .map(|(_, at, _, _)| at)
}

/// Whether `b` continues `a`'s run across a small gap of at most `limit`
/// metres: they meet end to end, or one ends at the other's side (a branch).
/// The gap then lies in line with the end of one of them; elements side by
/// side have it across their run instead.
pub(super) fn joins(a: &Prepared, b: &Prepared, limit: f32) -> bool {
    let Some((pa, pb, d)) = closest_points(a, b, limit) else {
        return false;
    };
    let dir = if d > 1e-4 { (pb - pa) / d } else { Vec3::ZERO };
    let at_end = |p: &Prepared, point: Vec3, dir: Vec3| {
        let Some(f) = RunFrame::of(&p.triangles) else {
            return false;
        };
        let reach = (f.length() * 0.1).clamp(0.02, 0.1);
        let t = (point - f.origin).dot(f.axis);
        let near_end = t < f.along[0] + reach || t > f.along[1] - reach;
        near_end && (d <= 1e-4 || dir.dot(f.axis).abs() > 0.7)
    };
    at_end(a, pa, dir) || at_end(b, pb, -dir)
}

/// Most point-triangle tests the surface comparison may spend on one pair.
const DUPLICATE_SURFACE_BUDGET: usize = 50_000_000;

/// Two elements with the same shape in the same place, whatever their class
/// or tessellation: the boxes agree within the tolerance, and each surface
/// lies on the other.
fn duplicate(a: &Prepared, b: &Prepared, tolerance: f32) -> Option<Detection> {
    let offset = (a.bounds.min - b.bounds.min)
        .abs()
        .max((a.bounds.max - b.bounds.max).abs())
        .max_element();
    if offset > tolerance {
        return None;
    }
    // Rounding in exported coordinates needs a little room even at 0 mm.
    let tolerance = tolerance.max(1e-4);
    let same_vertices =
        vertices_on_vertices(a, b, tolerance) && vertices_on_vertices(b, a, tolerance);
    let same_shape = same_vertices
        || (4 * a.triangles.len() * b.triangles.len() <= DUPLICATE_SURFACE_BUDGET
            && surface_on_surface(a, b, tolerance)
            && surface_on_surface(b, a, tolerance));
    same_shape.then(|| (FindingKind::Duplicate, a.bounds.center(), a.bounds, offset))
}

/// Every corner of `a` has a corner of `b` within `tolerance`: the fast test
/// for copies that share their tessellation.
fn vertices_on_vertices(a: &Prepared, b: &Prepared, tolerance: f32) -> bool {
    let cell = |p: Vec3| (p / tolerance).floor().as_i64vec3();
    let mut grid: FxHashMap<glam::I64Vec3, Vec<Vec3>> = FxHashMap::default();
    for p in b.triangles.iter().flatten() {
        grid.entry(cell(*p)).or_default().push(*p);
    }
    a.triangles.iter().flatten().all(|p| {
        let c = cell(*p);
        (-1..=1).any(|x| {
            (-1..=1).any(|y| {
                (-1..=1).any(|z| {
                    grid.get(&(c + glam::I64Vec3::new(x, y, z)))
                        .is_some_and(|points| points.iter().any(|q| p.distance(*q) <= tolerance))
                })
            })
        })
    })
}

/// Every corner and triangle centre of `a` lies within `tolerance` of the
/// surface of `b`. Catches copies with a different tessellation.
fn surface_on_surface(a: &Prepared, b: &Prepared, tolerance: f32) -> bool {
    let on_b = |p: Vec3| {
        b.triangles.iter().zip(&b.boxes).any(|(t, bounds)| {
            let grown = Aabb {
                min: bounds.min - Vec3::splat(tolerance),
                max: bounds.max + Vec3::splat(tolerance),
            };
            grown.contains_point(p) && closest_point_on_triangle(p, t).distance(p) <= tolerance
        })
    };
    a.triangles.iter().all(|t| {
        let centre = (t[0] + t[1] + t[2]) / 3.0;
        t.iter().all(|p| on_b(*p)) && on_b(centre)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::geom::tests::box_triangles;

    fn prepared(min: Vec3, max: Vec3) -> Prepared {
        let triangles = box_triangles(min, max);
        let boxes: Vec<Aabb> = triangles.iter().map(triangle_aabb).collect();
        Prepared {
            model: 0,
            element: 0,
            bounds: Aabb { min, max },
            triangles: triangles.into(),
            boxes,
        }
    }

    #[test]
    fn pipe_through_slab_is_a_clash_with_slab_depth() {
        let slab = prepared(Vec3::new(-2.0, -2.0, 0.0), Vec3::new(2.0, 2.0, 0.25));
        let pipe = prepared(Vec3::new(-0.05, -0.05, -1.0), Vec3::new(0.05, 0.05, 1.0));
        let (kind, _, _, depth) = clash(&pipe, &slab, 0.01).expect("clash");
        assert_eq!(kind, FindingKind::Clash);
        // Limited by the pipe width (0.1) rather than the slab (0.25).
        assert!((depth - 0.1).abs() < 0.01, "depth {depth}");
    }

    #[test]
    fn shallow_overlap_is_within_tolerance() {
        let column = prepared(Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.4, 0.4, 3.0));
        // Beam reaches 4 mm into the column face.
        let beam = prepared(Vec3::new(0.396, 0.1, 2.5), Vec3::new(5.0, 0.3, 2.9));
        assert!(clash(&beam, &column, 0.010).is_none());
        let (_, _, _, depth) = clash(&beam, &column, 0.001).expect("deeper than 1 mm");
        assert!((depth - 0.004).abs() < 0.001, "depth {depth}");
    }

    #[test]
    fn touching_boxes_do_not_clash() {
        let a = prepared(Vec3::ZERO, Vec3::ONE);
        let b = prepared(Vec3::new(1.0, 0.0, 0.0), Vec3::new(2.0, 1.0, 1.0));
        assert!(clash(&a, &b, 0.0).is_none());
    }

    #[test]
    fn element_inside_another() {
        let outer = prepared(Vec3::ZERO, Vec3::splat(2.0));
        let inner = prepared(Vec3::splat(0.5), Vec3::splat(1.0));
        let (kind, ..) = clash(&inner, &outer, 0.01).expect("inside");
        assert_eq!(kind, FindingKind::Inside);
    }

    #[test]
    fn clearance_reports_distance() {
        let a = prepared(Vec3::ZERO, Vec3::ONE);
        let b = prepared(Vec3::new(1.03, 0.0, 0.0), Vec3::new(2.0, 1.0, 1.0));
        let (_, _, _, distance) = clearance(&a, &b, 0.05).expect("too close");
        assert!((distance - 0.03).abs() < 1e-4);
        assert!(clearance(&a, &b, 0.02).is_none());
    }

    #[test]
    fn box_index_finds_what_a_full_scan_finds() {
        // A row of small boxes and one long one, on a 60 m site.
        let mut list: Vec<Prepared> = (0..60)
            .map(|i| {
                let x = i as f32;
                prepared(
                    Vec3::new(x, (i % 7) as f32, 0.0),
                    Vec3::new(x + 0.5, (i % 7) as f32 + 0.5, 1.0),
                )
            })
            .collect();
        list.push(prepared(
            Vec3::new(0.0, 3.0, 0.0),
            Vec3::new(60.0, 3.2, 0.3),
        ));
        let items: Vec<usize> = (0..list.len()).collect();
        let index = BoxIndex::new(&list, &items);
        for probe in [
            Aabb {
                min: Vec3::new(10.2, 0.0, 0.0),
                max: Vec3::new(14.0, 6.0, 1.0),
            },
            Aabb {
                min: Vec3::new(-5.0, -5.0, -1.0),
                max: Vec3::new(-1.0, -1.0, 0.0),
            },
            Aabb {
                min: Vec3::new(30.0, 3.1, 0.0),
                max: Vec3::new(30.1, 3.15, 0.1),
            },
        ] {
            let full: Vec<usize> = items
                .iter()
                .copied()
                .filter(|&i| list[i].bounds.intersects(&probe))
                .collect();
            let near: Vec<usize> = index
                .near(&probe)
                .into_iter()
                .filter(|&i| list[i].bounds.intersects(&probe))
                .collect();
            assert_eq!(near, full);
        }
    }

    #[test]
    fn crossing_elements_have_zero_clearance() {
        // The pipe's vertices sit 1 m from the slab; its sides cross it.
        let slab = prepared(Vec3::new(-2.0, -2.0, 0.0), Vec3::new(2.0, 2.0, 0.25));
        let pipe = prepared(Vec3::new(-0.05, -0.05, -1.0), Vec3::new(0.05, 0.05, 1.0));
        assert_eq!(distance(&pipe, &slab, 0.05), Some(0.0));
        let inner = prepared(Vec3::splat(0.5), Vec3::splat(1.0));
        let outer = prepared(Vec3::ZERO, Vec3::splat(2.0));
        assert_eq!(distance(&inner, &outer, 0.05), Some(0.0));
    }

    fn from_triangles(triangles: Vec<Triangle>) -> Prepared {
        let boxes: Vec<Aabb> = triangles.iter().map(triangle_aabb).collect();
        let bounds = boxes.iter().fold(Aabb::EMPTY, |acc, b| acc.union(b));
        Prepared {
            model: 0,
            element: 0,
            triangles: triangles.into(),
            boxes,
            bounds,
        }
    }

    /// Each triangle split in four, as another exporter might tessellate it.
    fn subdivided(triangles: Vec<Triangle>) -> Vec<Triangle> {
        triangles
            .into_iter()
            .flat_map(|[a, b, c]| {
                let (ab, bc, ca) = ((a + b) / 2.0, (b + c) / 2.0, (c + a) / 2.0);
                [[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]
            })
            .collect()
    }

    #[test]
    fn identical_boxes_are_duplicates() {
        let a = prepared(Vec3::ZERO, Vec3::new(4.0, 0.2, 3.0));
        let b = prepared(Vec3::new(0.002, 0.0, 0.0), Vec3::new(4.002, 0.2, 3.0));
        let (kind, _, _, offset) = duplicate(&a, &b, 0.005).expect("duplicate");
        assert_eq!(kind, FindingKind::Duplicate);
        assert!((offset - 0.002).abs() < 1e-4);
    }

    #[test]
    fn retessellated_copy_is_a_duplicate() {
        let a = prepared(Vec3::ZERO, Vec3::ONE);
        let b = from_triangles(subdivided(box_triangles(Vec3::ZERO, Vec3::ONE)));
        assert_ne!(a.triangles.len(), b.triangles.len());
        assert!(duplicate(&a, &b, 0.005).is_some());
        assert!(duplicate(&b, &a, 0.005).is_some());
    }

    #[test]
    fn same_box_but_different_shape_is_not_a_duplicate() {
        let cube = prepared(Vec3::ZERO, Vec3::ONE);
        // An L that fills the same bounding box.
        let mut l = box_triangles(Vec3::ZERO, Vec3::new(1.0, 0.5, 1.0));
        l.extend(box_triangles(
            Vec3::new(0.0, 0.5, 0.0),
            Vec3::new(0.5, 1.0, 1.0),
        ));
        let l = from_triangles(l);
        assert_eq!(l.bounds.max, Vec3::ONE);
        assert!(duplicate(&cube, &l, 0.005).is_none());
        assert!(duplicate(&l, &cube, 0.005).is_none());
    }

    #[test]
    fn copy_moved_beyond_tolerance_is_not_a_duplicate() {
        let a = prepared(Vec3::ZERO, Vec3::ONE);
        let b = prepared(Vec3::new(0.01, 0.0, 0.0), Vec3::new(1.01, 1.0, 1.0));
        assert!(duplicate(&a, &b, 0.005).is_none());
    }

    #[test]
    fn finding_ids_ignore_pair_order() {
        assert_eq!(
            finding_id("s", "r", "A", "B"),
            finding_id("s", "r", "B", "A")
        );
        assert_ne!(
            finding_id("s", "r", "A", "B"),
            finding_id("s", "r2", "A", "B")
        );
        assert_eq!(finding_id("s", "r", "A", "B").len(), 36);
    }
}
