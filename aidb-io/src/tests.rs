use std::io::Write;
use std::sync::Arc;

use aidb::common::RandomAccessFile;
use aidb::{FileReadRequest, FileSystem, PosixFs, ReadSpan};
use tempfile::TempDir;

use crate::align::BufferPool;
use crate::file::{IoRandomAccessFile, OpenFile};
use crate::stats::IoStatsHandle;
use crate::{DirectIoFs, IoConfig, IoUringFs};

fn write_file(path: &std::path::Path, data: &[u8]) {
    let mut f = std::fs::File::create(path).expect("create test file");
    f.write_all(data).expect("write test file");
    f.sync_all().expect("sync test file");
}

fn test_pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect()
}

#[test]
fn direct_fs_reads_spans_and_isolates_errors() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("one.sst");
    let data = test_pattern(20 * 1024 + 13);
    write_file(&path, &data);
    let fs = DirectIoFs::with_config(IoConfig {
        queue_depth: 8,
        alignment: 0,
    });
    let raf = fs.open_random_access(&path).expect("open");
    assert_eq!(raf.len().expect("len"), data.len() as u64);
    let mut exact = vec![0u8; 777];
    raf.read_exact_at(1234, &mut exact).expect("read exact");
    assert_eq!(&exact[..], &data[1234..1234 + 777]);

    let spans = [
        ReadSpan::new(0, 4096),
        ReadSpan::new(4000, 300),
        ReadSpan::new(10_000, 0),
        ReadSpan::new(data.len() as u64 - 11, 11),
        ReadSpan::new(data.len() as u64 - 4, 16),
    ];
    let results = raf.read_multi_at(&spans);
    assert_eq!(results.len(), spans.len());
    for (idx, span) in spans.iter().enumerate() {
        if span.offset as usize + span.len > data.len() {
            assert!(results[idx].is_err(), "span {idx} must fail");
        } else if span.len == 0 {
            assert_eq!(results[idx].as_ref().expect("zero span").len(), 0);
        } else {
            assert_eq!(
                results[idx].as_ref().expect("span ok").as_ref(),
                &data[span.offset as usize..span.offset as usize + span.len]
            );
        }
    }
    let stats = fs.stats();
    assert_eq!(stats.direct_open_successes + stats.direct_open_fallbacks, 1);
    assert!(stats.batch_read_calls >= 1);
    if stats.direct_open_successes > 0 {
        assert!(stats.aligned_bytes >= stats.requested_bytes);
    }
}

#[test]
fn uring_fs_matches_posix_for_exact_and_batch_reads() {
    let dir = TempDir::new().expect("tempdir");
    let p1 = dir.path().join("a.sst");
    let p2 = dir.path().join("b.sst");
    let d1 = test_pattern(64 * 1024 + 123);
    let d2 = test_pattern(48 * 1024 + 77);
    write_file(&p1, &d1);
    write_file(&p2, &d2);
    let posix = PosixFs::new();
    let fs = IoUringFs::with_config(IoConfig {
        queue_depth: 8,
        alignment: 0,
    });
    let f1 = fs.open_random_access(&p1).expect("open a");
    let f2 = fs.open_random_access(&p2).expect("open b");
    let pf1 = posix.open_random_access(&p1).expect("open posix a");
    let pf2 = posix.open_random_access(&p2).expect("open posix b");

    let exact_offset = 4093u64;
    let mut exact = vec![0u8; 9000];
    f1.read_exact_at(exact_offset, &mut exact)
        .expect("read exact");
    let mut expected = vec![0u8; 9000];
    pf1.read_exact_at(exact_offset, &mut expected)
        .expect("posix exact");
    assert_eq!(exact, expected);

    let s1 = [
        ReadSpan::new(0, 4096),
        ReadSpan::new(4090, 6000),
        ReadSpan::new(60_000, 6000),
        ReadSpan::new(d1.len() as u64 - 4, 10),
    ];
    let s2 = [
        ReadSpan::new(123, 4096),
        ReadSpan::new(8192, 13),
        ReadSpan::new(d2.len() as u64 - 20, 20),
    ];
    let requests = [
        FileReadRequest {
            file: f1.as_ref(),
            span: s1[0],
        },
        FileReadRequest {
            file: f2.as_ref(),
            span: s2[0],
        },
        FileReadRequest {
            file: f1.as_ref(),
            span: s1[1],
        },
        FileReadRequest {
            file: f1.as_ref(),
            span: s1[2],
        },
        FileReadRequest {
            file: f2.as_ref(),
            span: s2[1],
        },
        FileReadRequest {
            file: f1.as_ref(),
            span: s1[3],
        },
        FileReadRequest {
            file: f2.as_ref(),
            span: s2[2],
        },
    ];
    let posix_requests = [
        FileReadRequest {
            file: pf1.as_ref(),
            span: s1[0],
        },
        FileReadRequest {
            file: pf2.as_ref(),
            span: s2[0],
        },
        FileReadRequest {
            file: pf1.as_ref(),
            span: s1[1],
        },
        FileReadRequest {
            file: pf1.as_ref(),
            span: s1[2],
        },
        FileReadRequest {
            file: pf2.as_ref(),
            span: s2[1],
        },
        FileReadRequest {
            file: pf1.as_ref(),
            span: s1[3],
        },
        FileReadRequest {
            file: pf2.as_ref(),
            span: s2[2],
        },
    ];
    let got = fs.read_multi_at(&requests);
    let expected = posix.read_multi_at(&posix_requests);
    assert_eq!(got.len(), requests.len());
    for (idx, (got_res, posix_res)) in got.iter().zip(expected.iter()).enumerate() {
        match (got_res.as_ref(), posix_res.as_ref()) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "span {idx}"),
            (Err(_), Err(_)) => {}
            other => panic!("mismatched result at {idx}: {other:?}"),
        }
    }
    let stats = fs.stats();
    assert_eq!(stats.batch_read_calls, 1);
    assert_eq!(stats.batch_read_requests, requests.len() as u64);
    if fs.uring_available() {
        assert!(stats.io_uring_batches >= 1);
        assert!(stats.io_uring_requests >= 1);
    } else {
        assert!(stats.io_uring_fallbacks >= 1);
    }
}

#[test]
fn direct_and_uring_handle_non_sst_and_small_files() {
    let dir = TempDir::new().expect("tempdir");
    let p = dir.path().join("small.bin");
    write_file(&p, b"hello direct world");
    for fs in [
        Arc::new(DirectIoFs::new()) as Arc<dyn FileSystem>,
        Arc::new(IoUringFs::new()) as Arc<dyn FileSystem>,
    ] {
        let raf = fs.open_random_access(&p).expect("open");
        let mut buf = vec![0u8; 5];
        raf.read_exact_at(6, &mut buf).expect("read");
        assert_eq!(&buf, b"direc");
        let out = raf.read_multi_at(&[
            ReadSpan::new(0, 5),
            ReadSpan::new(6, 6),
            ReadSpan::new(13, 5),
        ]);
        assert_eq!(out[0].as_ref().expect("0").as_ref(), b"hello");
        assert_eq!(out[1].as_ref().expect("1").as_ref(), b"direct");
        assert_eq!(out[2].as_ref().expect("2").as_ref(), b"world");
    }
}

#[test]
fn direct_open_failure_degrades_to_buffered_reads_and_stats() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("fallback.sst");
    let data = test_pattern(9017);
    write_file(&path, &data);
    let stats = IoStatsHandle::new();
    let pool = BufferPool::new(4, stats.clone());
    let state = OpenFile::open_with_direct_opener(
        &path,
        true,
        IoConfig::default(),
        stats.clone(),
        pool,
        |_| Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
    )
    .expect("open fallback");
    assert!(!state.is_direct());
    assert_eq!(stats.snapshot().direct_open_successes, 0);
    assert_eq!(stats.snapshot().direct_open_fallbacks, 1);
    let raf = IoRandomAccessFile::new(state);
    let mut exact = vec![0u8; 1234];
    raf.read_exact_at(777, &mut exact).expect("fallback exact");
    assert_eq!(&exact[..], &data[777..777 + 1234]);
    let spans = [
        ReadSpan::new(0, 4096),
        ReadSpan::new(4090, 100),
        ReadSpan::new(data.len() as u64 - 10, 10),
    ];
    let got = raf.read_multi_at(&spans);
    for (idx, span) in spans.iter().enumerate() {
        assert_eq!(
            got[idx].as_ref().expect("fallback span").as_ref(),
            &data[span.offset as usize..span.offset as usize + span.len]
        );
    }
    let snapshot = stats.snapshot();
    assert!(snapshot.batch_read_calls >= 1);
    assert_eq!(snapshot.direct_read_fallbacks, 0);
    assert_eq!(snapshot.requested_bytes, 0);
}
