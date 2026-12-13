use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SourceConfig, SourceId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SceneId(pub Uuid);

impl SceneId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SceneId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemId(pub Uuid);

impl ItemId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ItemId {
    fn default() -> Self {
        Self::new()
    }
}

/// Pixels cropped from each edge of the *source* frame before transforming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Crop {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

/// Placement of a scene item on the canvas (canvas = base resolution).
/// The (cropped) source is scaled by `scale`, rotated by `rotation_deg`
/// around its centre, and its top-left corner (pre-rotation) is at `position`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Transform {
    pub position: [f32; 2],
    pub scale: [f32; 2],
    pub rotation_deg: f32,
    pub crop: Crop,
}

impl Default for Transform {
    fn default() -> Self {
        Self { position: [0.0, 0.0], scale: [1.0, 1.0], rotation_deg: 0.0, crop: Crop::default() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleFilter {
    Nearest,
    #[default]
    Bilinear,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneItem {
    pub id: ItemId,
    pub source: SourceId,
    pub visible: bool,
    pub locked: bool,
    pub transform: Transform,
    /// 0.0..=1.0
    pub opacity: f32,
    pub filter: ScaleFilter,
}

impl SceneItem {
    pub fn new(source: SourceId) -> Self {
        Self {
            id: ItemId::new(),
            source,
            visible: true,
            locked: false,
            transform: Transform::default(),
            opacity: 1.0,
            filter: ScaleFilter::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: SceneId,
    pub name: String,
    /// Draw order: index 0 is drawn first (bottom), last is on top.
    pub items: Vec<SceneItem>,
}

impl Scene {
    pub fn new(name: impl Into<String>) -> Self {
        Self { id: SceneId::new(), name: name.into(), items: Vec::new() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Cut,
    #[default]
    Fade,
    SlideLeft,
    SlideRight,
    Swipe,
    FadeToColor,
}

impl TransitionKind {
    pub const ALL: [TransitionKind; 6] = [
        TransitionKind::Cut,
        TransitionKind::Fade,
        TransitionKind::SlideLeft,
        TransitionKind::SlideRight,
        TransitionKind::Swipe,
        TransitionKind::FadeToColor,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            TransitionKind::Cut => "Cut",
            TransitionKind::Fade => "Fade",
            TransitionKind::SlideLeft => "Slide Left",
            TransitionKind::SlideRight => "Slide Right",
            TransitionKind::Swipe => "Swipe",
            TransitionKind::FadeToColor => "Fade to Black",
        }
    }
}

/// Per-source mixer state (only for sources with audio).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerChannel {
    pub source: SourceId,
    /// Gain in dB, -inf..=+26. Use f32::NEG_INFINITY sparingly; UI clamps at -60.
    pub volume_db: f32,
    pub muted: bool,
    /// Play this source to the local monitoring output.
    pub monitor: bool,
    /// Stereo balance -1.0 (left) ..= 1.0 (right).
    pub balance: f32,
    /// RNNoise noise suppression. None = automatic: on for microphones
    /// (`AudioInput`), off for everything else.
    #[serde(default)]
    pub noise_suppression: Option<bool>,
}

impl MixerChannel {
    pub fn new(source: SourceId) -> Self {
        Self { source, volume_db: 0.0, muted: false, monitor: false, balance: 0.0, noise_suppression: None }
    }

    /// Whether noise suppression applies to a source of this kind, resolving
    /// the automatic default.
    pub fn noise_suppression_for(&self, kind: &crate::SourceKind) -> bool {
        self.noise_suppression
            .unwrap_or(matches!(kind, crate::SourceKind::AudioInput { .. }))
    }
}

/// Everything the user builds: saved as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneCollection {
    pub name: String,
    pub sources: Vec<SourceConfig>,
    pub scenes: Vec<Scene>,
    /// Scene on program (what is recorded/streamed).
    pub program_scene: Option<SceneId>,
    /// Scene in preview (studio mode).
    pub preview_scene: Option<SceneId>,
    pub mixer: Vec<MixerChannel>,
    pub transition: TransitionKind,
    pub transition_ms: u32,
}

impl Default for SceneCollection {
    fn default() -> Self {
        let scene = Scene::new("Scene");
        Self {
            name: "Untitled".into(),
            sources: Vec::new(),
            program_scene: Some(scene.id),
            preview_scene: Some(scene.id),
            scenes: vec![scene],
            mixer: Vec::new(),
            transition: TransitionKind::Fade,
            transition_ms: 300,
        }
    }
}

impl SceneCollection {
    pub fn scene(&self, id: SceneId) -> Option<&Scene> {
        self.scenes.iter().find(|s| s.id == id)
    }

    pub fn scene_mut(&mut self, id: SceneId) -> Option<&mut Scene> {
        self.scenes.iter_mut().find(|s| s.id == id)
    }

    pub fn source(&self, id: SourceId) -> Option<&SourceConfig> {
        self.sources.iter().find(|s| s.id == id)
    }

    pub fn source_mut(&mut self, id: SourceId) -> Option<&mut SourceConfig> {
        self.sources.iter_mut().find(|s| s.id == id)
    }
}
