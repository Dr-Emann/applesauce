use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use resource_fork::ResourceFork;
use std::fs::File;
use std::hint::black_box;
use std::io::{BufWriter, Read, Write};
use tempfile::NamedTempFile;

const DATA_SIZE: usize = 512 * 1024;

// applesauce writes one compressed block per 64 KiB of input, so write sizes vary with how well
// the data compresses, up to about 64 KiB. `BufWriter` only coalesces writes smaller than its
// capacity (8 KiB by default), so include a size below that.
const CHUNK_SIZES: [usize; 3] = [4 * 1024, 32 * 1024, 64 * 1024];

const BUFFER_SIZES_KIB: [usize; 2] = [8, 128];

fn criterion_benchmark(c: &mut Criterion) {
    let data = random_data();
    let mut g = c.benchmark_group("write");
    g.throughput(Throughput::Bytes(data.len() as u64));
    for chunk_size in CHUNK_SIZES {
        g.bench_function(BenchmarkId::new("rsrc_path", chunk_size), |b| {
            b.iter_batched_ref(
                || NamedTempFile::new().unwrap(),
                |file| {
                    let rsrc_file = File::create(file.path().join("..namedfork/rsrc")).unwrap();
                    write_chunks(rsrc_file, &data, chunk_size);
                },
                // Limit the number of open files
                BatchSize::LargeInput,
            );
        });
        g.bench_function(BenchmarkId::new("xattr", chunk_size), |b| {
            b.iter_batched_ref(
                || NamedTempFile::new().unwrap(),
                |file| write_chunks(ResourceFork::new(file.as_file()), &data, chunk_size),
                // Limit the number of open files
                BatchSize::LargeInput,
            );
        });
        for buffer_size in BUFFER_SIZES_KIB {
            let name = format!("xattr_buf_writer_{buffer_size}k");
            g.bench_function(BenchmarkId::new(name, chunk_size), |b| {
                b.iter_batched_ref(
                    || NamedTempFile::new().unwrap(),
                    |file| {
                        let rsrc_file = ResourceFork::new(file.as_file());
                        let rsrc_file = BufWriter::with_capacity(buffer_size * 1024, rsrc_file);
                        write_chunks(rsrc_file, &data, chunk_size);
                    },
                    // Limit the number of open files
                    BatchSize::LargeInput,
                );
            });
        }
    }
    g.finish();

    let mut output_data = vec![0; data.len()];
    let mut g = c.benchmark_group("read");
    g.throughput(Throughput::Bytes(data.len() as u64));
    g.bench_function("rsrc_path", |b| {
        b.iter_batched_ref(
            || {
                let file = NamedTempFile::new().unwrap();
                let mut rsrc_file = File::create(file.path().join("..namedfork/rsrc")).unwrap();
                rsrc_file.write_all(&data).unwrap();
                file
            },
            |file| {
                let mut rsrc_file = File::open(file.path().join("..namedfork/rsrc")).unwrap();
                rsrc_file.read_exact(&mut output_data).unwrap();
            },
            // Limit the number of open files
            BatchSize::LargeInput,
        );
    });
    g.bench_function("xattr", |b| {
        b.iter_batched_ref(
            || {
                let file = NamedTempFile::new().unwrap();
                let mut rsrc_file = ResourceFork::new(file.as_file());
                rsrc_file.write_all(&data).unwrap();
                file
            },
            |file| {
                let mut rsrc_file = ResourceFork::new(file.as_file());
                rsrc_file.read_exact(&mut output_data).unwrap();
            },
            // Limit the number of open files
            BatchSize::LargeInput,
        );
    });
    g.finish();
}

fn write_chunks(mut writer: impl Write, data: &[u8], chunk_size: usize) {
    for chunk in data.chunks(chunk_size) {
        writer.write_all(chunk).unwrap();
    }
    writer.flush().unwrap();
}

fn random_data() -> Vec<u8> {
    let mut data = vec![0; DATA_SIZE];
    let mut rng = Xorshift32 { state: 0x193a6754 };
    rng.fill_bytes(&mut data);
    black_box(data)
}

struct Xorshift32 {
    state: u32,
}

impl Xorshift32 {
    fn next(&mut self) -> u32 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 17;
        self.state ^= self.state << 5;
        self.state
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut iter = buf.chunks_exact_mut(4);
        for chunk in &mut iter {
            let value = self.next();
            chunk.copy_from_slice(&value.to_le_bytes());
        }
        let remainder = iter.into_remainder();
        if remainder.is_empty() {
            return;
        }
        remainder.copy_from_slice(&self.next().to_le_bytes()[..remainder.len()]);
    }
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
