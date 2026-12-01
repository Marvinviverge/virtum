//! Systèmes sans moteur de VM (tout sauf Linux pour l'instant) : Virtum compile, et chaque
//! opération refuse avec un message clair.

use std::path::Path;

use anyhow::{bail, Result};

use super::{Hypervisor, NetworkArgs, Resources, VmState};
use crate::tr;

pub(crate) struct Unsupported;

fn refuse<T>() -> Result<T> {
    bail!(tr!(
        fr: "Virtum ne prend en charge que Linux pour l'instant.",
        en: "Virtum only supports Linux for now."
    ))
}

impl Hypervisor for Unsupported {
    fn exists(&self, _vm_id: &str) -> bool {
        false
    }

    fn state(&self, _vm_id: &str) -> Result<VmState> {
        refuse()
    }

    fn kill(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn remove(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn set_autostart(&self, _vm_id: &str, _enabled: bool) -> Result<()> {
        refuse()
    }

    fn resources(&self, _vm_id: &str) -> Result<Resources> {
        refuse()
    }

    fn stored_resources(&self, _instance_dir: &Path) -> Result<Option<Resources>> {
        refuse()
    }

    fn set_resources(
        &self,
        _instance_dir: &Path,
        _vm_id: &str,
        _resources: Resources,
        _network: NetworkArgs<'_>,
    ) -> Result<()> {
        refuse()
    }
}
