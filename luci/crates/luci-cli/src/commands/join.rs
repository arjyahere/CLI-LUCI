use anyhow::Result;
use crate::ipc_client::IpcClient;
use crate::display;
use luci_common::IpcCommand;

pub async fn execute(client: &IpcClient, invite_code: &str, allow_insecure: bool) -> Result<()> {
    display::print_banner();
    display::print_header("JOINING NETWORK");

    if !luci_common::InviteCode::decode(invite_code).map(|c| c.fingerprint().is_some()).unwrap_or(false) {
        if !allow_insecure {
            display::print_error("Invite code has no host fingerprint. Use a fresh invite from /create, or pass --insecure for a trusted LAN only.");
            return Ok(());
        }
        println!("  {}Warning: joining without fingerprint check (trusted LAN only).{}", display::YELLOW, display::RESET);
        println!();
    }

    println!("  {}Joining network with invite code...{}", display::DIM, display::RESET);
    println!();

    let response = client.send(IpcCommand::JoinNetwork {
        invite_code: invite_code.to_string(),
        allow_insecure,
    })?;

    if response.is_success() {
        display::print_success("Successfully joined the network!");
        println!();
        println!("  {}You are now connected to the distributed cluster.{}", display::DIM, display::RESET);
        println!();
        println!("  {}Try these commands:{}", display::DIM, display::RESET);
        println!("    {}/devices{}       View all nodes in the network", display::CYAN, display::RESET);
        println!("    {}/resources{}    See combined cluster resources", display::CYAN, display::RESET);
        println!("    {}/run <script>{}  Execute a job on the cluster", display::CYAN, display::RESET);
        println!();
    } else if let Some(msg) = response.error_message() {
        display::print_error(msg);
    }

    Ok(())
}
