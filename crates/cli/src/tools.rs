use tokn_session_tools::{ToolEntry, ToolGroup, ToolId, ToolInventory, ToolSource, ToolStore, host_inventory};

pub(crate) const USAGE: &str = "tokn-session tools list [--json]\n  tokn-session tools install|update|remove <tool>";

#[derive(Debug)]
pub(crate) enum ToolCommand {
  Help,
  List { json: bool },
  Install(ToolId),
  Update(ToolId),
  Remove(ToolId),
}

impl ToolCommand {
  pub fn parse(args: &[String]) -> Result<Self, String> {
    match args {
      [] => Ok(Self::List { json: false }),
      [action] if matches!(action.as_str(), "--help" | "-h" | "help") => Ok(Self::Help),
      [action] if action == "list" => Ok(Self::List { json: false }),
      [action, opt] if action == "list" && opt == "--json" => Ok(Self::List { json: true }),
      [action, tool] => match action.as_str() {
        "install" => Ok(Self::Install(tool.parse()?)),
        "update" => Ok(Self::Update(tool.parse()?)),
        "remove" => Ok(Self::Remove(tool.parse()?)),
        _ => Err(USAGE.into()),
      },
      _ => Err(USAGE.into()),
    }
  }

  pub fn run(self) -> Result<(), String> {
    if matches!(self, Self::Help) {
      println!("{USAGE}");
      return Ok(());
    }
    if let Self::List { json } = self {
      let inventory = host_inventory(&[])?;
      if json {
        println!(
          "{}",
          serde_json::to_string_pretty(&inventory).map_err(|e| e.to_string())?
        );
        return Ok(());
      }
      print_inventory(&inventory);
      return Ok(());
    }
    let store = ToolStore::for_host()?;
    let current = |tool| {
      store
        .installed(tool)?
        .ok_or_else(|| "Tokn has no installed copy of this tool".to_owned())
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|e| e.to_string())?;
    match self {
      Self::Install(tool) => runtime.block_on(store.install(tool)),
      Self::Update(tool) => runtime.block_on(store.update(tool, &current(tool)?.generation)),
      Self::Remove(tool) => store.remove(tool, &current(tool)?.generation),
      _ => unreachable!(),
    }
  }
}

fn print_inventory(inventory: &ToolInventory) {
  for group in ToolGroup::ALL {
    if group != ToolGroup::Tokn {
      println!();
    }
    println!("{}", group.label());
    for tool in inventory.tools.iter().filter(|tool| tool.group == group) {
      print_tool(tool);
    }
    if group == ToolGroup::Common {
      for endpoint in &inventory.endpoints {
        println!("  {} (external MCP)  {}", endpoint.name, endpoint.url);
      }
    }
  }
}

fn print_tool(tool: &ToolEntry) {
  println!("  {} ({})", tool.name, tool.id);
  if let Some(issue) = &tool.issue {
    println!("    {issue}");
  } else if tool.copies.is_empty() {
    println!("    No copies found");
  }
  for copy in &tool.copies {
    let source = match copy.source {
      ToolSource::Bundled => "Bundled",
      ToolSource::ToknInstalled => "Tokn-installed",
      ToolSource::External => "External",
    };
    let status = if !copy.ready {
      " [repair needed]"
    } else if copy.selected {
      " [default]"
    } else {
      ""
    };
    println!(
      "    {source}{status}  {}  {}",
      copy.version.as_deref().unwrap_or("unknown version"),
      copy.path.display()
    );
  }
}
