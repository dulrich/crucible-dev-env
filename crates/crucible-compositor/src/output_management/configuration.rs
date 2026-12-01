//! The configuration side of the protocol: `zwlr_output_configuration_v1` and its head objects,
//! collecting one client's requested changes for [`super::decide::decide`].

use std::sync::{Arc, Mutex};

use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self as cfg_head, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self as cfg, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self as head, ZwlrOutputHeadV1},
};
use smithay::reexports::wayland_server::protocol::wl_output::Transform as WlTransform;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource, WEnum,
};
use smithay::utils::Transform;

use crate::state::{Backend, CrucibleState};

use super::decide::{HeadRequest, SetError};
use super::protocol::{HeadData, ModeData};

/// `wl_output.transform` to Smithay's, `None` outside the enum.
fn transform_from_wl(t: WEnum<WlTransform>) -> Option<Transform> {
    Some(match t {
        WEnum::Value(WlTransform::Normal) => Transform::Normal,
        WEnum::Value(WlTransform::_90) => Transform::_90,
        WEnum::Value(WlTransform::_180) => Transform::_180,
        WEnum::Value(WlTransform::_270) => Transform::_270,
        WEnum::Value(WlTransform::Flipped) => Transform::Flipped,
        WEnum::Value(WlTransform::Flipped90) => Transform::Flipped90,
        WEnum::Value(WlTransform::Flipped180) => Transform::Flipped180,
        WEnum::Value(WlTransform::Flipped270) => Transform::Flipped270,
        _ => return None,
    })
}

/// A configuration in progress.
#[derive(Debug)]
pub struct PendingConfig {
    pub(super) serial: u32,
    pub(super) used: bool,
    pub(super) heads: Vec<PendingHead>,
}

/// One configured head.
#[derive(Debug)]
pub(super) enum PendingHead {
    Disable(u64),
    Enable(Arc<Mutex<HeadRequest>>),
}

impl PendingHead {
    fn head(&self) -> u64 {
        match self {
            Self::Disable(id) => *id,
            Self::Enable(r) => lock(r).head,
        }
    }
}

/// Configuration user data.
pub type ConfigData = Mutex<PendingConfig>;
/// Configuration-head user data.
pub type ConfigHeadData = Arc<Mutex<HeadRequest>>;

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl From<SetError> for cfg_head::Error {
    fn from(e: SetError) -> Self {
        match e {
            SetError::AlreadySet => Self::AlreadySet,
            SetError::InvalidMode => Self::InvalidMode,
            SetError::InvalidCustomMode => Self::InvalidCustomMode,
            SetError::InvalidTransform => Self::InvalidTransform,
            SetError::InvalidScale => Self::InvalidScale,
            SetError::InvalidAdaptiveSync => Self::InvalidAdaptiveSyncState,
        }
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputConfigurationV1, ConfigData> for CrucibleState<B> {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: cfg::Request,
        data: &ConfigData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            cfg::Request::EnableHead { id, head } => {
                let head_id = head_id_of(resource, &head);
                let request = Arc::new(Mutex::new(HeadRequest {
                    head: head_id.unwrap_or_default(),
                    ..HeadRequest::default()
                }));
                data_init.init(id, Arc::clone(&request));
                if let Some(head_id) = head_id {
                    add_head(resource, data, head_id, PendingHead::Enable(request));
                }
            }
            cfg::Request::DisableHead { head } => {
                if let Some(head_id) = head_id_of(resource, &head) {
                    add_head(resource, data, head_id, PendingHead::Disable(head_id));
                }
            }
            cfg::Request::Apply => state.finish_configuration(resource, true),
            cfg::Request::Test => state.finish_configuration(resource, false),
            _ => {}
        }
    }
}

/// The id of a head object a client named in a configuration. A head object without our data
/// cannot be one we advertised: a protocol error on the configuration, never a silent id that
/// reads as a gone head (`cancelled`).
fn head_id_of(config: &ZwlrOutputConfigurationV1, head: &ZwlrOutputHeadV1) -> Option<u64> {
    let id = head.data::<HeadData>().map(|d| d.0);
    if id.is_none() {
        config.post_error(cfg::Error::UnconfiguredHead, "not a head of this manager");
    }
    id
}

/// Records one head of a configuration, raising `already_used` / `already_configured_head`.
fn add_head(config: &ZwlrOutputConfigurationV1, data: &ConfigData, id: u64, head: PendingHead) {
    let mut pending = lock(data);
    if pending.used {
        config.post_error(cfg::Error::AlreadyUsed, "configuration already used");
    } else if pending.heads.iter().any(|p| p.head() == id) {
        config.post_error(cfg::Error::AlreadyConfiguredHead, "head configured twice");
    } else {
        pending.heads.push(head);
    }
}

impl<B: Backend + 'static> Dispatch<ZwlrOutputConfigurationHeadV1, ConfigHeadData>
    for CrucibleState<B>
{
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputConfigurationHeadV1,
        request: cfg_head::Request,
        data: &ConfigHeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut r = lock(data);
        let result = match request {
            cfg_head::Request::SetMode { mode } => match mode.data::<ModeData>() {
                Some(m) => r.set_mode(m.head, m.index),
                None => Err(SetError::InvalidMode),
            },
            cfg_head::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => r.set_custom_mode(width, height, refresh),
            cfg_head::Request::SetPosition { x, y } => r.set_position(x, y),
            cfg_head::Request::SetTransform { transform } => {
                r.set_transform(transform_from_wl(transform))
            }
            cfg_head::Request::SetScale { scale } => r.set_scale(scale),
            cfg_head::Request::SetAdaptiveSync { state } => r.set_adaptive_sync(match state {
                WEnum::Value(head::AdaptiveSyncState::Enabled) => Some(true),
                WEnum::Value(head::AdaptiveSyncState::Disabled) => Some(false),
                _ => None,
            }),
            _ => Ok(()),
        };
        if let Err(e) = result {
            resource.post_error(cfg_head::Error::from(e), format!("{e:?}"));
        }
    }
}
