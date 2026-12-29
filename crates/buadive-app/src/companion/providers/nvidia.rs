//! NVIDIA NIM BYOK provider card (OpenAI-compatible transport).

use super::super::*;
use super::ByokUi;

fn key_edit(s: &CompanionState) -> &TextEdit {
    &s.nvidia_key_edit
}

fn key_edit_mut(s: &mut CompanionState) -> &mut TextEdit {
    &mut s.nvidia_key_edit
}

fn url_edit(s: &CompanionState) -> &TextEdit {
    &s.nvidia_url_edit
}

fn url_edit_mut(s: &mut CompanionState) -> &mut TextEdit {
    &mut s.nvidia_url_edit
}

pub(super) const UI: ByokUi = ByokUi {
    key_label: "NVIDIA access key",
    key_placeholder: "nvapi-...",
    key_edit,
    key_edit_mut,
    endpoint_label: "Custom endpoint (optional)",
    url_placeholder: "https://integrate.api.nvidia.com/v1",
    url_edit: Some(url_edit),
    url_edit_mut: Some(url_edit_mut),
    url_note: None,
    presets: &[],
    extras: super::no_extras,
};
