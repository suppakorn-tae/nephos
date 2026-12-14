//! Checks peak memory on large sparse QCOW2 files in an isolated test process.

use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    process::Command,
};

use tokio::io::BufReader;

use super::validate;

#[test]
fn large_sparse_qcow2_validation_stays_within_a_fixed_memory_budget() {
    const CHILD: &str = "NEPHOS_QCOW2_MEMORY_TEST_CHILD";
    const BUDGET_KIB: u64 = 128 * 1024;
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test =
            format!("{module}::large_sparse_qcow2_validation_stays_within_a_fixed_memory_budget");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
        return;
    }

    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            for (cluster, data_clusters, accepted) in [
                (64 * 1024, (31 << 30) / (64 * 1024), true),
                (4 * 1024, (16 << 30) / (4 * 1024), false),
            ] {
                let (file, len) = sparse_qcow2(cluster, data_clusters);
                let mut file = BufReader::new(tokio::fs::File::from_std(file));
                let valid = validate(&mut file, 0, len, None).await.unwrap();
                let peak = peak_rss_kib();
                assert!(
                    peak <= BUDGET_KIB,
                    "peak RSS {peak} KiB exceeds {BUDGET_KIB} KiB"
                );
                assert_eq!(valid, accepted, "{data_clusters} mapped data clusters");
            }
        });
}

fn peak_rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn sparse_qcow2(cluster: usize, data_clusters: usize) -> (File, u64) {
    let l2_entries = cluster / 8;
    let l2_clusters = data_clusters.div_ceil(l2_entries);
    let l1_clusters = l2_clusters.div_ceil(l2_entries);
    let ref_table_clusters = 8;
    let other_clusters = 1 + ref_table_clusters + l1_clusters + l2_clusters + data_clusters;
    // Each refcount block covers cluster / 2 entries, including its own reference.
    let ref_blocks = other_clusters.div_ceil(cluster / 2 - 1);
    assert!(ref_blocks <= ref_table_clusters * l2_entries);
    let first_ref_block = 1 + ref_table_clusters;
    let first_l1 = first_ref_block + ref_blocks;
    let first_l2 = first_l1 + l1_clusters;
    let first_data = first_l2 + l2_clusters;
    let total = other_clusters + ref_blocks;
    let offset = |index: usize| (index * cluster) as u64;

    let mut file = BufWriter::new(tempfile::tempfile().unwrap());
    let mut header = vec![0; cluster];
    header[..8].copy_from_slice(b"QFI\xfb\0\0\0\x02");
    header[20..24].copy_from_slice(&cluster.ilog2().to_be_bytes());
    header[24..32].copy_from_slice(&offset(data_clusters).to_be_bytes());
    header[36..40].copy_from_slice(&(l2_clusters as u32).to_be_bytes());
    header[40..48].copy_from_slice(&offset(first_l1).to_be_bytes());
    header[48..56].copy_from_slice(&offset(1).to_be_bytes());
    header[56..60].copy_from_slice(&(ref_table_clusters as u32).to_be_bytes());
    file.write_all(&header).unwrap();

    for index in 0..ref_table_clusters * l2_entries {
        let entry = if index < ref_blocks {
            offset(first_ref_block + index)
        } else {
            0
        };
        file.write_all(&entry.to_be_bytes()).unwrap();
    }
    for index in 0..ref_blocks * (cluster / 2) {
        file.write_all(&u16::from(index < total).to_be_bytes())
            .unwrap();
    }
    for (start, used, slots) in [
        (first_l2, l2_clusters, l1_clusters * l2_entries),
        (first_data, data_clusters, l2_clusters * l2_entries),
    ] {
        for index in 0..slots {
            let entry = if index < used {
                offset(start + index) | super::COPIED
            } else {
                0
            };
            file.write_all(&entry.to_be_bytes()).unwrap();
        }
    }
    let file = file.into_inner().unwrap();
    let len = offset(total);
    file.set_len(len).unwrap();
    (file, len)
}
