fn main() -> anyhow::Result<()> {
  if let Some(result) = tokn_swarm::run_workspace_observer_if_requested() {
    return result;
  }
  tokn_swarm::run_cli()
}
