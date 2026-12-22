use std::error::Error;

/// Generates the Rust code of both interfaces. `protox` reads the files, so no `protoc` is needed.
fn main() -> Result<(), Box<dyn Error>> {
    let csi_interface = protox::compile(["proto/csi.proto"], ["proto"])?;
    // Calls that this driver does not offer, such as snapshots, answer UNIMPLEMENTED by themselves.
    tonic_prost_build::configure()
        .generate_default_stubs(true)
        .compile_fds(csi_interface)?;

    // Our own interface gets no default answers: the compiler reports a call that nobody implemented.
    let agent_interface = protox::compile(["proto/agent.proto"], ["proto"])?;
    tonic_prost_build::configure().compile_fds(agent_interface)?;

    println!("cargo::rerun-if-changed=proto");
    Ok(())
}
