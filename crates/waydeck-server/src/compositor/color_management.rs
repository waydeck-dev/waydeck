use std::collections::HashMap;
use std::sync::Mutex;

use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_creator_icc_v1::{self, WpImageDescriptionCreatorIccV1},
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
};
use tracing::{debug, info};
use waydeck_proto::HdrMetadata;

/// Color space / transfer function of a Wayland client surface buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SurfaceColorSpace {
    /// Standard sRGB / BT.709 SDR surface (`[0..1]` gamma-encoded).
    #[default]
    Sdr,
    /// HDR10: BT.2020 primaries + SMPTE ST.2084 PQ transfer function.
    Hdr10Pq,
    /// Windows scRGB: BT.709/sRGB primaries + extended linear transfer (`1.0 = 80 nits`).
    ScRgbLinear,
    /// HLG: BT.2020 primaries + ARIB STD-B67 HLG transfer function.
    HdrHlg,
}

/// Committed per-surface color description and optional HDR10 mastering metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurfaceColorState {
    pub color_space: SurfaceColorSpace,
    pub hdr_metadata: Option<HdrMetadata>,
}

/// Internal description carried by each `wp_image_description_v1` resource.
#[derive(Debug, Clone, Copy)]
pub struct ImageDescriptionData {
    pub identity: u32,
    pub allow_get_information: bool,
    pub primaries_named: Option<wp_color_manager_v1::Primaries>,
    pub tf_named: Option<wp_color_manager_v1::TransferFunction>,
    pub hdr_metadata: Option<HdrMetadata>,
    pub reference_luminance: u32,
    pub color_space: SurfaceColorSpace,
}

impl ImageDescriptionData {
    fn sdr_output(identity: u32) -> Self {
        Self {
            identity,
            allow_get_information: true,
            primaries_named: Some(wp_color_manager_v1::Primaries::Srgb),
            tf_named: Some(wp_color_manager_v1::TransferFunction::Gamma22),
            hdr_metadata: None,
            reference_luminance: 80,
            color_space: SurfaceColorSpace::Sdr,
        }
    }

    fn hdr10_output(identity: u32, meta: HdrMetadata) -> Self {
        Self {
            identity,
            allow_get_information: true,
            primaries_named: Some(wp_color_manager_v1::Primaries::Bt2020),
            tf_named: Some(wp_color_manager_v1::TransferFunction::St2084Pq),
            hdr_metadata: Some(meta),
            reference_luminance: 203,
            color_space: SurfaceColorSpace::Hdr10Pq,
        }
    }

    fn windows_scrgb(identity: u32) -> Self {
        Self {
            identity,
            allow_get_information: false,
            primaries_named: Some(wp_color_manager_v1::Primaries::Srgb),
            tf_named: Some(wp_color_manager_v1::TransferFunction::ExtLinear),
            hdr_metadata: Some(HdrMetadata::default_bt2020_1000nit()),
            reference_luminance: 80,
            color_space: SurfaceColorSpace::ScRgbLinear,
        }
    }
}

#[derive(Debug, Default)]
pub struct ParametricCreatorData {
    tf_named: Option<wp_color_manager_v1::TransferFunction>,
    primaries_named: Option<wp_color_manager_v1::Primaries>,
    custom_primaries: Option<([(u16, u16); 3], (u16, u16))>,
    mastering_primaries: Option<([(u16, u16); 3], (u16, u16))>,
    min_lum: Option<u16>,
    max_lum: Option<u16>,
    mastering_min_lum: Option<u16>,
    mastering_max_lum: Option<u16>,
    reference_lum: Option<u32>,
    max_cll: Option<u16>,
    max_fall: Option<u16>,
}

/// Converts Wayland `color-management-v1` chromaticity coordinate (`val * 1_000_000`)
/// to SMPTE ST.2086 / Moonlight coordinate (`val * 50_000`).
#[inline]
fn wayland_1m_to_st2086(v: i32) -> u16 {
    (v.max(0) / 20).min(50_000) as u16
}

/// Converts SMPTE ST.2086 chromaticity coordinate (`val * 50_000`) to Wayland `1_000_000` scale.
#[inline]
fn st2086_to_wayland_1m(v: u16) -> i32 {
    (v as i32) * 20
}

fn classify_surface_color(
    tf: Option<wp_color_manager_v1::TransferFunction>,
    primaries: Option<wp_color_manager_v1::Primaries>,
) -> SurfaceColorSpace {
    match tf {
        Some(wp_color_manager_v1::TransferFunction::St2084Pq) => SurfaceColorSpace::Hdr10Pq,
        Some(wp_color_manager_v1::TransferFunction::ExtLinear) => SurfaceColorSpace::ScRgbLinear,
        Some(wp_color_manager_v1::TransferFunction::Hlg) => SurfaceColorSpace::HdrHlg,
        _ => {
            if matches!(primaries, Some(wp_color_manager_v1::Primaries::Bt2020)) {
                SurfaceColorSpace::Hdr10Pq
            } else {
                SurfaceColorSpace::Sdr
            }
        }
    }
}

/// State backing `wp_color_manager_v1` in the headless Smithay compositor.
pub struct ColorManagementState {
    hdr_enabled: bool,
    output_hdr_metadata: HdrMetadata,
    next_identity: u32,
    output_identity: u32,
    outputs: Vec<Weak<WpColorManagementOutputV1>>,
    feedbacks: Vec<Weak<WpColorManagementSurfaceFeedbackV1>>,
    /// Pending (uncommitted) color state keyed by `wl_surface` object ID.
    pending_surfaces: HashMap<smithay::reexports::wayland_server::backend::ObjectId, SurfaceColorState>,
    /// Committed color state keyed by `wl_surface` object ID.
    committed_surfaces: HashMap<smithay::reexports::wayland_server::backend::ObjectId, SurfaceColorState>,
}

impl ColorManagementState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<WpColorManagerV1, ()> + 'static,
    {
        dh.create_global::<D, WpColorManagerV1, _>(1, ());
        info!("advertising wp_color_manager_v1 (HDR color management)");
        Self {
            hdr_enabled: false,
            output_hdr_metadata: HdrMetadata::default_bt2020_1000nit(),
            next_identity: 2,
            output_identity: 1,
            outputs: Vec::new(),
            feedbacks: Vec::new(),
            pending_surfaces: HashMap::new(),
            committed_surfaces: HashMap::new(),
        }
    }

    pub fn is_hdr_enabled(&self) -> bool {
        self.hdr_enabled
    }

    fn alloc_identity(&mut self) -> u32 {
        let id = self.next_identity;
        self.next_identity = self.next_identity.wrapping_add(1).max(1);
        id
    }

    fn current_output_description(&self) -> ImageDescriptionData {
        if self.hdr_enabled {
            ImageDescriptionData::hdr10_output(self.output_identity, self.output_hdr_metadata)
        } else {
            ImageDescriptionData::sdr_output(self.output_identity)
        }
    }

    /// Toggles HDR capability on the virtual Wayland output and notifies all bound
    /// `wp_color_management_output_v1` and `wp_color_management_surface_feedback_v1` clients.
    pub fn set_hdr_mode(&mut self, enabled: bool) {
        if self.hdr_enabled == enabled {
            return;
        }
        self.hdr_enabled = enabled;
        self.output_identity = self.alloc_identity();
        let new_id = self.output_identity;

        self.outputs.retain(|w| {
            if let Ok(out) = w.upgrade() {
                out.image_description_changed();
                true
            } else {
                false
            }
        });
        self.feedbacks.retain(|w| {
            if let Ok(fb) = w.upgrade() {
                fb.preferred_changed(new_id);
                true
            } else {
                false
            }
        });

        info!(
            hdr_enabled = enabled,
            output_identity = new_id,
            outputs = self.outputs.len(),
            feedbacks = self.feedbacks.len(),
            "Wayland output color management mode updated"
        );
    }

    /// Promotes any double-buffered `wp_color_management_surface_v1` change on `wl_surface.commit`.
    pub fn on_surface_commit(&mut self, surface: &WlSurface) {
        let id = surface.id();
        if let Some(pending) = self.pending_surfaces.remove(&id) {
            debug!(
                color_space = ?pending.color_space,
                has_hdr_meta = pending.hdr_metadata.is_some(),
                "committed Wayland surface color description"
            );
            self.committed_surfaces.insert(id, pending);
        }
    }

    /// Returns the committed color space & optional HDR10 metadata for `surface`.
    pub fn surface_color_state(&self, surface: &WlSurface) -> SurfaceColorState {
        self.committed_surfaces
            .get(&surface.id())
            .copied()
            .unwrap_or_default()
    }
}

pub trait ColorManagementHandler: Sized {
    fn color_management_state(&mut self) -> &mut ColorManagementState;
}

impl<D> GlobalDispatch<WpColorManagerV1, (), D> for ColorManagementState
where
    D: GlobalDispatch<WpColorManagerV1, ()>
        + Dispatch<WpColorManagerV1, ()>
        + ColorManagementHandler
        + 'static,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());

        // Advertise supported rendering intents.
        manager.supported_intent(wp_color_manager_v1::RenderIntent::Perceptual);
        manager.supported_intent(wp_color_manager_v1::RenderIntent::Relative);

        // Advertise supported features (parametric HDR10 + Windows scRGB for Wine/Proton/games).
        manager.supported_feature(wp_color_manager_v1::Feature::Parametric);
        manager.supported_feature(wp_color_manager_v1::Feature::SetPrimaries);
        manager.supported_feature(wp_color_manager_v1::Feature::SetLuminances);
        manager.supported_feature(wp_color_manager_v1::Feature::SetMasteringDisplayPrimaries);
        manager.supported_feature(wp_color_manager_v1::Feature::ExtendedTargetVolume);
        manager.supported_feature(wp_color_manager_v1::Feature::WindowsScrgb);

        // Advertise supported named transfer functions.
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::Gamma22);
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::Srgb);
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::Bt1886);
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::ExtLinear);
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::St2084Pq);
        manager.supported_tf_named(wp_color_manager_v1::TransferFunction::Hlg);

        // Advertise supported named color primaries.
        manager.supported_primaries_named(wp_color_manager_v1::Primaries::Srgb);
        manager.supported_primaries_named(wp_color_manager_v1::Primaries::Bt2020);
        manager.supported_primaries_named(wp_color_manager_v1::Primaries::DisplayP3);

        manager.done();
    }
}

impl<D> Dispatch<WpColorManagerV1, (), D> for ColorManagementState
where
    D: Dispatch<WpColorManagerV1, ()>
        + Dispatch<WpColorManagementOutputV1, ()>
        + Dispatch<WpColorManagementSurfaceV1, Weak<WlSurface>>
        + Dispatch<WpColorManagementSurfaceFeedbackV1, Weak<WlSurface>>
        + Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<ParametricCreatorData>>
        + Dispatch<WpImageDescriptionCreatorIccV1, ()>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_manager_v1::Request::Destroy => {}
            wp_color_manager_v1::Request::GetOutput { id, output: _ } => {
                let out = data_init.init(id, ());
                state.color_management_state().outputs.push(out.downgrade());
            }
            wp_color_manager_v1::Request::GetSurface { id, surface } => {
                let _surf = data_init.init(id, surface.downgrade());
            }
            wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface } => {
                let fb = data_init.init(id, surface.downgrade());
                state
                    .color_management_state()
                    .feedbacks
                    .push(fb.downgrade());
            }
            wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
                let _creator = data_init.init(obj, Mutex::new(ParametricCreatorData::default()));
            }
            wp_color_manager_v1::Request::CreateIccCreator { obj } => {
                let _creator = data_init.init(obj, ());
            }
            wp_color_manager_v1::Request::CreateWindowsScrgb { image_description } => {
                let cm = state.color_management_state();
                let ident = cm.alloc_identity();
                let desc_data = ImageDescriptionData::windows_scrgb(ident);
                let desc = data_init.init(image_description, desc_data);
                desc.ready(ident);
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpColorManagementOutputV1, (), D> for ColorManagementState
where
    D: Dispatch<WpColorManagementOutputV1, ()>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_output_v1::Request::Destroy => {}
            wp_color_management_output_v1::Request::GetImageDescription { image_description } => {
                let desc_data = state.color_management_state().current_output_description();
                let desc = data_init.init(image_description, desc_data);
                desc.ready(desc_data.identity);
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpColorManagementSurfaceV1, Weak<WlSurface>, D> for ColorManagementState
where
    D: Dispatch<WpColorManagementSurfaceV1, Weak<WlSurface>>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        surface_weak: &Weak<WlSurface>,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_surface_v1::Request::Destroy => {
                if let Ok(surf) = surface_weak.upgrade() {
                    let cm = state.color_management_state();
                    cm.pending_surfaces.remove(&surf.id());
                    cm.committed_surfaces.remove(&surf.id());
                }
            }
            wp_color_management_surface_v1::Request::SetImageDescription {
                image_description,
                render_intent: _,
            } => {
                if let (Ok(surf), Some(desc)) = (
                    surface_weak.upgrade(),
                    image_description.data::<ImageDescriptionData>(),
                ) {
                    state.color_management_state().pending_surfaces.insert(
                        surf.id(),
                        SurfaceColorState {
                            color_space: desc.color_space,
                            hdr_metadata: desc.hdr_metadata,
                        },
                    );
                }
            }
            wp_color_management_surface_v1::Request::UnsetImageDescription => {
                if let Ok(surf) = surface_weak.upgrade() {
                    state
                        .color_management_state()
                        .pending_surfaces
                        .insert(surf.id(), SurfaceColorState::default());
                }
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpColorManagementSurfaceFeedbackV1, Weak<WlSurface>, D> for ColorManagementState
where
    D: Dispatch<WpColorManagementSurfaceFeedbackV1, Weak<WlSurface>>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        _surface_weak: &Weak<WlSurface>,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_color_management_surface_feedback_v1::Request::Destroy => {}
            wp_color_management_surface_feedback_v1::Request::GetPreferred { image_description }
            | wp_color_management_surface_feedback_v1::Request::GetPreferredParametric {
                image_description,
            } => {
                let desc_data = state.color_management_state().current_output_description();
                let desc = data_init.init(image_description, desc_data);
                desc.ready(desc_data.identity);
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpImageDescriptionCreatorIccV1, (), D> for ColorManagementState
where
    D: Dispatch<WpImageDescriptionCreatorIccV1, ()>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpImageDescriptionCreatorIccV1,
        request: wp_image_description_creator_icc_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        if let wp_image_description_creator_icc_v1::Request::Create { image_description } = request
        {
            let ident = state.color_management_state().alloc_identity();
            let desc = data_init.init(image_description, ImageDescriptionData::sdr_output(ident));
            desc.failed(
                wp_image_description_v1::Cause::Unsupported,
                "ICC profiles are not supported; use parametric or windows_scrgb".into(),
            );
        }
    }
}

impl<D> Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<ParametricCreatorData>, D>
    for ColorManagementState
where
    D: Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<ParametricCreatorData>>
        + Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        data: &Mutex<ParametricCreatorData>,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let mut params = data.lock().unwrap();
        match request {
            wp_image_description_creator_params_v1::Request::SetTfNamed { tf } => {
                if let smithay::reexports::wayland_server::WEnum::Value(v) = tf {
                    params.tf_named = Some(v);
                }
            }
            wp_image_description_creator_params_v1::Request::SetPrimariesNamed { primaries } => {
                if let smithay::reexports::wayland_server::WEnum::Value(v) = primaries {
                    params.primaries_named = Some(v);
                }
            }
            wp_image_description_creator_params_v1::Request::SetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                params.custom_primaries = Some((
                    [
                        (wayland_1m_to_st2086(r_x), wayland_1m_to_st2086(r_y)),
                        (wayland_1m_to_st2086(g_x), wayland_1m_to_st2086(g_y)),
                        (wayland_1m_to_st2086(b_x), wayland_1m_to_st2086(b_y)),
                    ],
                    (wayland_1m_to_st2086(w_x), wayland_1m_to_st2086(w_y)),
                ));
            }
            wp_image_description_creator_params_v1::Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => {
                params.min_lum = Some(min_lum.min(u16::MAX as u32) as u16);
                params.max_lum = Some(max_lum.min(u16::MAX as u32) as u16);
                params.reference_lum = Some(reference_lum);
            }
            wp_image_description_creator_params_v1::Request::SetMasteringDisplayPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                params.mastering_primaries = Some((
                    [
                        (wayland_1m_to_st2086(r_x), wayland_1m_to_st2086(r_y)),
                        (wayland_1m_to_st2086(g_x), wayland_1m_to_st2086(g_y)),
                        (wayland_1m_to_st2086(b_x), wayland_1m_to_st2086(b_y)),
                    ],
                    (wayland_1m_to_st2086(w_x), wayland_1m_to_st2086(w_y)),
                ));
            }
            wp_image_description_creator_params_v1::Request::SetMasteringLuminance {
                min_lum,
                max_lum,
            } => {
                params.mastering_min_lum = Some(min_lum.min(u16::MAX as u32) as u16);
                params.mastering_max_lum = Some(max_lum.min(u16::MAX as u32) as u16);
            }
            wp_image_description_creator_params_v1::Request::SetMaxCll { max_cll } => {
                params.max_cll = Some(max_cll.min(u16::MAX as u32) as u16);
            }
            wp_image_description_creator_params_v1::Request::SetMaxFall { max_fall } => {
                params.max_fall = Some(max_fall.min(u16::MAX as u32) as u16);
            }
            wp_image_description_creator_params_v1::Request::Create { image_description } => {
                let color_space = classify_surface_color(params.tf_named, params.primaries_named);
                let is_hdr = color_space != SurfaceColorSpace::Sdr;
                let hdr_metadata = if is_hdr {
                    let mut meta = HdrMetadata::default_bt2020_1000nit();
                    if let Some((prim, wp)) = params.mastering_primaries.or(params.custom_primaries)
                    {
                        meta.display_primaries = prim;
                        meta.white_point = wp;
                    }
                    if let Some(max_l) = params.mastering_max_lum.or(params.max_lum)
                        && max_l > 0
                    {
                        meta.max_display_luminance = max_l;
                    }
                    if let Some(min_l) = params.mastering_min_lum.or(params.min_lum) {
                        meta.min_display_luminance = min_l;
                    }
                    if let Some(cll) = params.max_cll
                        && cll > 0
                    {
                        meta.max_content_light_level = cll;
                    }
                    if let Some(fall) = params.max_fall
                        && fall > 0
                    {
                        meta.max_frame_average_light_level = fall;
                        meta.max_full_frame_luminance = fall;
                    }
                    Some(meta)
                } else {
                    None
                };
                let ident = state.color_management_state().alloc_identity();
                let desc_data = ImageDescriptionData {
                    identity: ident,
                    allow_get_information: false,
                    primaries_named: params.primaries_named,
                    tf_named: params.tf_named,
                    hdr_metadata,
                    reference_luminance: params
                        .reference_lum
                        .unwrap_or(if is_hdr { 203 } else { 80 }),
                    color_space,
                };
                drop(params);
                let desc = data_init.init(image_description, desc_data);
                desc.ready(ident);
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpImageDescriptionV1, ImageDescriptionData, D> for ColorManagementState
where
    D: Dispatch<WpImageDescriptionV1, ImageDescriptionData>
        + Dispatch<WpImageDescriptionInfoV1, ()>
        + ColorManagementHandler
        + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        data: &ImageDescriptionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_image_description_v1::Request::Destroy => {}
            wp_image_description_v1::Request::GetInformation { information } => {
                if !data.allow_get_information {
                    resource.post_error(
                        wp_image_description_v1::Error::NoInformation,
                        "image description does not allow get_information",
                    );
                    return;
                }
                let info = data_init.init(information, ());
                if let Some(prim) = data.primaries_named {
                    info.primaries_named(prim);
                }
                if let Some(tf) = data.tf_named {
                    info.tf_named(tf);
                }
                if let Some(meta) = data.hdr_metadata {
                    let p = meta.display_primaries;
                    let w = meta.white_point;
                    info.primaries(
                        st2086_to_wayland_1m(p[0].0),
                        st2086_to_wayland_1m(p[0].1),
                        st2086_to_wayland_1m(p[1].0),
                        st2086_to_wayland_1m(p[1].1),
                        st2086_to_wayland_1m(p[2].0),
                        st2086_to_wayland_1m(p[2].1),
                        st2086_to_wayland_1m(w.0),
                        st2086_to_wayland_1m(w.1),
                    );
                    info.luminances(
                        meta.min_display_luminance as u32,
                        meta.max_display_luminance as u32,
                        data.reference_luminance,
                    );
                    info.target_primaries(
                        st2086_to_wayland_1m(p[0].0),
                        st2086_to_wayland_1m(p[0].1),
                        st2086_to_wayland_1m(p[1].0),
                        st2086_to_wayland_1m(p[1].1),
                        st2086_to_wayland_1m(p[2].0),
                        st2086_to_wayland_1m(p[2].1),
                        st2086_to_wayland_1m(w.0),
                        st2086_to_wayland_1m(w.1),
                    );
                    info.target_luminance(
                        meta.min_display_luminance as u32,
                        meta.max_display_luminance as u32,
                    );
                    info.target_max_cll(meta.max_content_light_level as u32);
                    info.target_max_fall(meta.max_frame_average_light_level as u32);
                } else {
                    // Standard sRGB / BT.709 primaries (scaled by 1_000_000)
                    info.primaries(
                        640_000, 330_000, // R
                        300_000, 600_000, // G
                        150_000, 60_000,  // B
                        312_700, 329_000, // D65
                    );
                    info.luminances(2_000, 80, 80);
                    info.target_primaries(
                        640_000, 330_000,
                        300_000, 600_000,
                        150_000, 60_000,
                        312_700, 329_000,
                    );
                    info.target_luminance(2_000, 80);
                }
                info.done();
            }
            _ => {}
        }
    }
}

impl<D> Dispatch<WpImageDescriptionInfoV1, (), D> for ColorManagementState
where
    D: Dispatch<WpImageDescriptionInfoV1, ()> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: wp_image_description_info_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // `wp_image_description_info_v1` has no client requests.
    }
}

#[macro_export]
macro_rules! delegate_color_management {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::WpColorManagerV1: ()
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_manager_v1::WpColorManagerV1: ()
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_output_v1::WpColorManagementOutputV1: ()
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_surface_v1::WpColorManagementSurfaceV1:
                    smithay::reexports::wayland_server::Weak<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1:
                    smithay::reexports::wayland_server::Weak<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1:
                    std::sync::Mutex<$crate::compositor::color_management::ParametricCreatorData>
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1: ()
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_v1::WpImageDescriptionV1:
                    $crate::compositor::color_management::ImageDescriptionData
            ] => $crate::compositor::color_management::ColorManagementState
        );
        smithay::reexports::wayland_server::delegate_dispatch!(
            $(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
                smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::WpImageDescriptionInfoV1: ()
            ] => $crate::compositor::color_management::ColorManagementState
        );
    };
}
