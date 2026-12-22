#[tokio::main(worker_threads = 3)]
async fn main() -> anyhow::Result<()> {
    let legacy = std::env::args_os().next().is_some_and(|name| {
        std::path::Path::new(&name)
            .file_name()
            .is_some_and(|n| n == "t3-mesh")
    });
    tetra_mesh::run(legacy).await
}
