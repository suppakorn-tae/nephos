//! Shared setup for the VM spec store tests: the seeded world, the request body, and
//! the member and SSH key helpers. Shares the harness of `tests.rs`.

use super::*;

mod addons;
mod create;
mod ip;
mod login;
mod patch;
mod quota;
mod rebuild;
mod regressions;
mod resize;
mod restore;
mod route;
mod security_groups;
mod tsnode;
mod volume_attachment;

/// What a VM spec points at: a subnet, a finished image build and a storage class.
struct VmWorld {
    subnet: Uuid,
    build: Uuid,
    class: Uuid,
}

async fn seed_vm_world(pool: &PgPool, project: Uuid) -> VmWorld {
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    for (id, kind, name) in [(vpc, "vpc", "net"), (subnet, "subnet", "sub")] {
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
            .bind(id)
            .bind(project)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("insert resource");
    }
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxtest01')",
    )
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert vpc");
    sqlx::query(
        "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id) \
         values ($1, 'subnet', $2, '172.16.5.0/24', 1001, 'nxsub001')",
    )
    .bind(subnet)
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert subnet");
    let release: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', '12', 'Debian 12', true) returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert release");
    let build: Uuid = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason, test_result) \
         values ($1, '1', 'manual', 'full') returning id",
    )
    .bind(release)
    .fetch_one(pool)
    .await
    .expect("insert build");
    let class: Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ('flex') returning id")
            .fetch_one(pool)
            .await
            .expect("insert class");
    VmWorld {
        subnet,
        build,
        class,
    }
}

fn vm_body(world: &VmWorld) -> Value {
    json!({
        "name": "web",
        "spec": {
            "image_build_id": world.build,
            "subnet_id": world.subnet,
            "vcpu": 2,
            "memory_mib": 2048,
            "boot_disk_gib": 20,
            "boot_storage_class_id": world.class,
            "login_user": "debian",
        }
    })
}

const KEY_SAVED: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDvqaOcw1cS5tOLE9yq0NsfKcJkuiOQuqKcB1IidWonF k1@nephos";
const KEY_PASTED: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAaekeIqEnVBZi8AeFsD5kLQFRUXdrgVw0YNm1XJ1yI+ k2@nephos";
const KEY_MEMBER: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILwbXegY9phl36xsVT3/bXudfF9Fa3zf7f66+fq0RHor k3@nephos";

async fn add_member(pool: &PgPool, project: Uuid, user: Uuid, role: &str) {
    sqlx::query(
        "insert into project_members (project_id, user_id, role) values ($1, $2, $3::project_role)",
    )
    .bind(project)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .expect("add member");
}

/// Saves `key` on the profile of `user`, returning the key's id.
async fn save_key(pool: &PgPool, user: Uuid, name: &str, key: &str, fp: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into ssh_keys (user_id, name, public_key, fingerprint) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(user)
    .bind(name)
    .bind(key)
    .bind(fp)
    .fetch_one(pool)
    .await
    .expect("save key")
}
