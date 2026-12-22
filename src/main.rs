#[tokio::main(worker_threads = 3)]
async fn main() -> anyhow::Result<()> {
    tetra_mesh::run(false).await
}
