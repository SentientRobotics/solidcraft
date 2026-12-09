//! Opening a design a feature at a time, for a caller that must keep doing other work while a
//! large design is read: the web app has one thread, which has to keep drawing frames (and offer
//! Cancel) meanwhile (#10198). [`OpenSteps::start`] reads the file, [`OpenSteps::step`] evaluates
//! the next feature of its timeline, and [`OpenSteps::finish`] puts the design in the session's
//! place as `doc.open` does. The result is the same design, evaluated the same way: each step
//! moves a copy's history marker one feature on, so the evaluation reuses every result before it.

use std::sync::Arc;

use serde_json::Value;
use solidcraft_doc::{Document, FeatureKind, Model, Visibility};

use super::{OpenChecks, opened_design, read_design};
use crate::params::bool_;
use crate::{Result, Session};

/// A design file being opened ([`OpenSteps::start`]).
pub struct OpenSteps {
    path: String,
    read_only: bool,
    disk: Option<solidcraft_io::design_lock::FileStamp>,
    /// The design as the session will hold it, its history marker moved to `next` meanwhile.
    doc: Arc<Document>,
    /// The history marker the design was saved with.
    marker: Option<usize>,
    visibility: Visibility,
    model: Model,
    /// Features evaluated so far, and where evaluation stops (the saved marker, or the end).
    next: usize,
    stop: usize,
    /// The model came from the file and needs no evaluation.
    adopted: bool,
    prepared_bodies: usize,
    /// Signature and link checks run on the open worker.
    checked: OpenChecks,
    /// What reading the bodies of linked designs said, of a design saved without them.
    linked: Vec<String>,
    /// Whether the design's saves keep the bodies of linked designs ([`Session::linked_bodies`]).
    linked_bodies: bool,
    /// The design as a model cache another build computed has it, to show while it is
    /// evaluated here ([`Self::take_provisional`]).
    provisional: Option<Session>,
    /// That cache, which the design keeps where its rebuild here differs from it
    /// (`open_saved_model`).
    stale: Option<solidcraft_doc::SavedModel>,
}

impl OpenSteps {
    /// Read the design file `doc.open` would open with parameters `p`, without evaluating it.
    /// `None` when `p` names a file `doc.open` reads in another way (a CAD, mesh or drawing file,
    /// or a point cloud), or asks for something only those take: run `doc.open` for it.
    pub fn start(p: &Value, validation: solidcraft_kernel::Validation) -> Result<Option<OpenSteps>> {
        let Some(path) = Self::supported_path(p) else { return Ok(None) };
        let verify = bool_(p, "verify").unwrap_or(false);
        // One reading gives the document, its cache, and the provenance of those bytes.
        let file = read_design(&mut Session::default(), path, verify)?;
        Self::from_file(p, validation, path, file).map(Some)
    }

    fn supported_path(p: &Value) -> Option<&str> {
        let path = p.get("path").and_then(Value::as_str)?;
        let other = solidcraft_io::is_step_path(path)
            || solidcraft_io::is_mesh_path(path)
            || solidcraft_io::is_point_cloud_path(path)
            || super::super::drawing_import_command(path).is_some()
            || ["body_index", "names", "up"].iter().any(|k| p.get(k).is_some_and(|v| !v.is_null()));
        (!other && !path.trim().is_empty() && path.len() < 4096).then_some(path)
    }

    /// Begin reading the file that a staged browser open will evaluate.
    #[cfg(target_arch = "wasm32")]
    pub fn start_read(p: &Value) -> Result<Option<solidcraft_io::DesignReadSteps>> {
        let Some(path) = Self::supported_path(p) else { return Ok(None) };
        let verify = bool_(p, "verify").unwrap_or(false);
        solidcraft_io::DesignReadSteps::start(path, verify).map(Some).map_err(|e| super::unreadable_design(path, &e.to_string()))
    }

    /// Use the completed read for the same open request.
    #[cfg(target_arch = "wasm32")]
    pub fn finish_read(p: &Value, validation: solidcraft_kernel::Validation, read: solidcraft_io::Result<solidcraft_io::DesignFile>) -> Result<Self> {
        let path = Self::supported_path(p).ok_or_else(|| crate::EngineError::Other("invalid path for a staged design open".into()))?;
        let mut file = read.map_err(|e| super::unreadable_design(path, &e.to_string()))?;
        if let Some(stem) = super::default_name_for(&file.doc.name, path) {
            file.doc.name = stem;
        }
        Self::from_file(p, validation, path, file)
    }

    fn from_file(p: &Value, validation: solidcraft_kernel::Validation, path: &str, file: solidcraft_io::DesignFile) -> Result<Self> {
        let read_only = bool_(p, "read_only").unwrap_or(false);
        let verify = bool_(p, "verify").unwrap_or(false);
        let disk = file.disk;
        let (mut doc, saved, chain) = (file.doc, file.model, file.chain);
        // A file with provenance must not adopt its excluded cache: the shield would then vouch
        // for geometry the signature does not cover.
        let signed = file.signed;
        let checked = OpenChecks {
            report: if verify { file.report } else { None },
            chain: chain.clone(),
            link_warning: super::super::design_link::component_link_open_warning(&doc, path),
        };
        super::super::component_link::resolve_design_links(&mut doc, Some(path));
        let which = super::super::component_link::LinkedRead::read(p, "doc.open")?;
        let linked = super::super::component_link::read_left_out_bodies(&mut doc, Some(path), validation, which);
        // A cache another build computed is shown while the design is evaluated, as `doc.open`
        // gives it; never for a signed file, whose signature does not cover a cache.
        let provisional =
            file.stale.as_ref().filter(|_| !file.signed).and_then(|stale| Session::provisional_from(doc.clone(), stale)).map(|provisional| {
                let mut provisional = provisional.located_with(Some(path), chain.clone());
                provisional.disk = disk;
                provisional
            });
        let stale = file.stale.filter(|_| !file.signed);
        let linked_bodies = !std::mem::take(&mut doc.linked_bodies_left_out);
        // What `Session::opened` does before it evaluates.
        solidcraft_io::vfs::install_checks();
        let visibility = std::mem::take(&mut doc.visibility);
        let doc = Arc::new(doc);
        let marker = doc.marker;
        let stop = marker.unwrap_or(usize::MAX).min(doc.features.len());
        // A model saved under another check mode holds that mode's results: evaluated again.
        let cached = saved
            .as_ref()
            .filter(|_| !signed && solidcraft_geom::env::var_os("NO_MODEL_CACHE").is_none())
            .and_then(|saved| Model::adopt_in_steps(&doc, saved).map_err(|e| log::info!("the saved model is not used: {e}")).ok())
            .filter(|(model, _)| model.validation() == validation && model.heals() == solidcraft_kernel::heals_tolerance_defects());
        let (model, next, adopted) = match cached {
            Some((model, next)) => (model, next.unwrap_or(stop), next.is_none()),
            None => (under(validation), 0, false),
        };
        let steps = OpenSteps {
            path: path.to_string(),
            read_only,
            disk,
            doc,
            marker,
            visibility,
            next,
            stop,
            adopted,
            prepared_bodies: 0,
            model,
            checked,
            linked,
            linked_bodies,
            provisional,
            stale,
        };
        Ok(steps)
    }

    /// The design as the file's model cache from another build has it ([`Session::provisional`]),
    /// to show while this build evaluates it: once, and only when the file keeps such a cache.
    pub fn take_provisional(&mut self) -> Option<Session> {
        self.provisional.take()
    }

    /// The file being opened.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Features evaluated so far, and how many there are to evaluate.
    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.stop)
    }

    /// Whether every feature has been evaluated ([`Self::finish`] is next).
    pub fn done(&self) -> bool {
        self.next >= self.stop
    }

    /// The STEP text of the next feature when it imports the whole file and is not suppressed.
    pub fn next_import(&self) -> Option<Arc<str>> {
        self.next_import_selection().and_then(|(text, index)| index.is_none().then_some(text))
    }

    /// The STEP text the next feature imports, when it is an import that is not suppressed, with
    /// the body occurrence it selects: a caller can read it in parts first
    /// (`kernel::StepReading::new_selection`), and while it holds that reading's result the step
    /// finds the file read.
    pub fn next_import_selection(&self) -> Option<(Arc<str>, Option<usize>)> {
        let f = self.doc.features.get(self.next).filter(|_| !self.done())?;
        match &f.kind {
            // An import kept as records has no STEP text to read first.
            FeatureKind::Import { step, records: None, body_index, .. } if !f.suppressed => Some((step.clone(), *body_index)),
            _ => None,
        }
    }

    /// Cache the reference meshes or exact bounds the next feature's lookups may need. Returning
    /// false lets the browser draw a frame before it continues the lookups on the same bodies.
    pub fn prepare_next(&mut self, in_budget: &dyn Fn() -> bool, prepare_bounds: &mut dyn FnMut(&solidcraft_kernel::Body, usize) -> bool) -> bool {
        let Some(feature) = self.doc.features.get(self.next).filter(|f| !self.done() && !f.suppressed) else { return true };
        let bounds = matches!(feature.kind, FeatureKind::Hole { .. });
        let meshes = feature.face_names.iter().any(|name| !name.is_empty());
        if !bounds && !meshes {
            return true;
        }
        let state = self.model.state();
        while let Some(body) = state.bodies.get(self.prepared_bodies) {
            if !in_budget() {
                return false;
            }
            if meshes {
                let _ = body.mesh();
            }
            if bounds && (!in_budget() || !prepare_bounds(&body.body, state.bodies.len())) {
                return false;
            }
            self.prepared_bodies += 1;
        }
        true
    }

    /// Evaluate the next feature. False once there is none left.
    pub fn step(&mut self) -> bool {
        if self.done() {
            return false;
        }
        self.next += 1;
        self.prepared_bodies = 0;
        Arc::make_mut(&mut self.doc).marker = Some(self.next);
        self.model.evaluate(&self.doc);
        !self.done()
    }

    /// Put the design in `s`'s place as `doc.open` does, and answer as it does. Features not
    /// yet evaluated are evaluated now.
    pub fn finish(mut self, s: &mut Session) -> Result<Value> {
        Arc::make_mut(&mut self.doc).marker = self.marker;
        // The results so far hold another mode's checks: evaluated again, as `Session::opened` would.
        if self.model.validation() != s.validation() {
            self.model = under(s.validation());
            self.adopted = false;
        }
        if !self.adopted {
            // Every result is current: this takes them all and keeps the placement proof
            // `Session::opened` keeps.
            self.model.evaluate_shared(&self.doc);
        }
        let opened = Session { linked_bodies: self.linked_bodies, ..Session::with_model(self.doc, self.visibility, self.model) }
            .located_with(Some(&self.path), self.checked.chain.clone());
        opened_design(s, opened, &self.path, self.read_only, self.disk, self.checked, self.linked, self.stale.as_ref())
    }
}

/// A model with no results yet, checking its features under `validation`.
fn under(validation: solidcraft_kernel::Validation) -> Model {
    let mut model = Model::default();
    model.set_validation(validation);
    model
}
