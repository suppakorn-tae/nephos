//! Load the original-guest provenance and recorded placement of an adopted VM.

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{Error, Result};

/// An adopted guest uses its original disks and devices, rather than an image
/// build or the image creation path's cloud-init settings.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Consumed by the adoption steps introduced separately.
pub(crate) struct AdoptedVmSpec {
    pub vm_id: Uuid,
    pub adoption_id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    pub subnet_id: Uuid,
    pub vmid: u32,
    pub host_id: Option<Uuid>,
    pub boot_storage_id: Option<Uuid>,
    pub source_vmid: u32,
    pub source_node: String,
    pub source_identity: Option<String>,
    pub vcpu: u32,
    pub memory_mib: u64,
    pub boot_disk_gib: u64,
    pub mac_address: String,
    pub private_ip: Option<String>,
}

/// Load only image-less VMs linked to an adoption in the same project.
#[allow(dead_code)] // The adoption steps will call this loader.
pub(crate) async fn load_adopted_vm(pool: &PgPool, vm_id: Uuid) -> Result<Option<AdoptedVmSpec>> {
    let row = sqlx::query(
        "select v.id, a.id as adoption_id, r.project_id, r.name, v.subnet_id, \
         v.vmid, v.host_id, v.boot_storage_id, a.source_vmid, a.source_node, \
         a.source_identity, v.vcpu, v.memory_mib, v.boot_disk_gib, \
         v.mac_address::text as mac_address, v.private_ip::text as private_ip \
         from virtual_machines v join resources r on r.id = v.id \
         join adoptions a on a.vm_id = v.id and a.project_id = r.project_id \
         where v.id = $1 and v.image_build_id is null",
    )
    .bind(vm_id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| {
        fn unsigned<T: TryFrom<i32>>(value: i32, column: &'static str) -> Result<T> {
            T::try_from(value).map_err(|_| Error::BadRowValue {
                column,
                value: value.to_string(),
            })
        }
        Ok(AdoptedVmSpec {
            vm_id: r.try_get("id")?,
            adoption_id: r.try_get("adoption_id")?,
            project_id: r.try_get("project_id")?,
            name: r.try_get("name")?,
            subnet_id: r.try_get("subnet_id")?,
            vmid: unsigned(r.try_get("vmid")?, "vmid")?,
            host_id: r.try_get("host_id")?,
            boot_storage_id: r.try_get("boot_storage_id")?,
            source_vmid: unsigned(r.try_get("source_vmid")?, "source_vmid")?,
            source_node: r.try_get("source_node")?,
            source_identity: r.try_get("source_identity")?,
            vcpu: unsigned(i32::from(r.try_get::<i16, _>("vcpu")?), "vcpu")?,
            memory_mib: unsigned(r.try_get("memory_mib")?, "memory_mib")?,
            boot_disk_gib: unsigned(r.try_get("boot_disk_gib")?, "boot_disk_gib")?,
            mac_address: r.try_get("mac_address")?,
            private_ip: r.try_get("private_ip")?,
        })
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_store::TestDatabase;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    async fn loads_only_matching_imageless_adoption() {
        let test = match TestDatabase::new().await {
            Ok(test) => test,
            Err(error) => {
                eprintln!("no test Postgres: {error}");
                return;
            }
        };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(test.url())
            .await
            .unwrap();
        sqlx::raw_sql(
            "create table resources (id uuid, project_id uuid, name text);
             create table virtual_machines (id uuid, subnet_id uuid, vmid integer, host_id uuid,
               boot_storage_id uuid, image_build_id uuid, vcpu smallint, memory_mib integer,
               boot_disk_gib integer, mac_address macaddr, private_ip inet);
             create table adoptions (id uuid, vm_id uuid, project_id uuid, source_vmid integer,
               source_node text, source_identity text);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let vm = Uuid::now_v7();
        let project = Uuid::now_v7();
        let subnet = Uuid::now_v7();
        let adoption = Uuid::now_v7();
        sqlx::query("insert into resources values ($1, $2, 'guest')")
            .bind(vm)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("insert into virtual_machines values ($1, $2, 10001, null, null, null, 4, 8192, 40, '02:00:00:00:00:01', '10.10.40.3')")
            .bind(vm).bind(subnet).execute(&pool).await.unwrap();
        assert!(load_adopted_vm(&pool, vm).await.unwrap().is_none());
        sqlx::query("insert into adoptions values ($1, $2, $3, 123, 'node-1', 'identity')")
            .bind(adoption)
            .bind(vm)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        let loaded = load_adopted_vm(&pool, vm).await.unwrap().unwrap();
        assert_eq!(
            loaded,
            AdoptedVmSpec {
                vm_id: vm,
                adoption_id: adoption,
                project_id: project,
                name: "guest".into(),
                subnet_id: subnet,
                vmid: 10001,
                host_id: None,
                boot_storage_id: None,
                source_vmid: 123,
                source_node: "node-1".into(),
                source_identity: Some("identity".into()),
                vcpu: 4,
                memory_mib: 8192,
                boot_disk_gib: 40,
                mac_address: "02:00:00:00:00:01".into(),
                private_ip: Some("10.10.40.3/32".into()),
            }
        );
        sqlx::query("update virtual_machines set image_build_id = $1")
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .unwrap();
        assert!(load_adopted_vm(&pool, vm).await.unwrap().is_none());
        sqlx::query("update virtual_machines set image_build_id = null")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update adoptions set project_id = $1")
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .unwrap();
        assert!(load_adopted_vm(&pool, vm).await.unwrap().is_none());
    }
}
