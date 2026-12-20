//! Integration: SSH key and cloud-init files for a new instance.
//!
//! The COW disk and the cloud-init ISO are built by the VM engine (internal to the crate):
//! see the tests of `src/hypervisor/libvirt/disk.rs`.

use std::fs;

use virtum::cloud_init::{write_meta_data, write_user_data, GuestUser};
use virtum::config;
use virtum::images::{ensure_image, resolve_image};
use virtum::ssh::{
    ensure_ssh_keypair, generate_guest_host_key, pin_guest_host_key, read_public_key,
};
use virtum::test_env::isolated_virtum_state;

#[tokio::test]
async fn prepare_instance_assets_without_base_image_download() {
    let _state = isolated_virtum_state();
    let paths = config::ensure_layout().await.unwrap();

    let keys = ensure_ssh_keypair(&paths.keys).unwrap();
    let pubkey = read_public_key(&keys.public_key).unwrap();

    let vm_id = "vm-test01";
    let instance_dir = paths.instances.join(vm_id);
    fs::create_dir_all(&instance_dir).unwrap();

    let host_key = generate_guest_host_key(&instance_dir).unwrap();
    write_user_data(
        &instance_dir,
        GuestUser {
            name: "virtum",
            ids: Some((1234567, 100)),
        },
        &pubkey,
        false,
        false,
        &[],
        Some(&host_key),
    )
    .unwrap();
    let user_data = fs::read_to_string(instance_dir.join("user-data")).unwrap();
    assert!(
        user_data.contains("useradd -m -u 1234567 -g 100 -s /bin/bash virtum"),
        "{user_data}"
    );
    pin_guest_host_key(&instance_dir, &host_key).unwrap();
    let known_hosts = fs::read_to_string(instance_dir.join("known_hosts")).unwrap();
    assert_eq!(known_hosts, format!("{vm_id} {}\n", host_key.public_key));
    write_meta_data(&instance_dir, vm_id, vm_id).unwrap();
}

#[tokio::test]
#[ignore = "requires network and ~400MB download"]
async fn download_debian_12_image() {
    let _state = isolated_virtum_state();
    let paths = config::ensure_layout().await.unwrap();
    let image = resolve_image("debian-12", &paths.images).unwrap();
    ensure_image(&image).await.unwrap();
    assert!(image.local_path.is_file());
    ensure_image(&image).await.unwrap();
}
