//! Read-only layout review from an existing session snapshot and resource catalog.
//! No server connection, pane creation, input, or terminal history replay.
use ilium_client::{app::App, config, ui};
use ilium_core::{
    resource_queue::{ResourceCatalog, ResourceClock},
    NodeId, Tree,
};
use ratatui::{backend::TestBackend, layout::Rect, Terminal};
use serde::Deserialize;
use serde_json::json;
use std::{error::Error, fs::File, io::BufReader, path::PathBuf};

#[derive(Deserialize)]
struct Snapshot {
    tree: Tree,
}

fn main() {
    if let Err(error) = review() {
        println!("{}", json!({"type":"error","message":error.to_string()}));
        std::process::exit(1);
    }
}

fn review() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut next = || {
        args.next()
            .map(PathBuf::from)
            .ok_or("usage: session_layout SNAPSHOT CATALOG CONFIG_DIR PANE_ID WIDTH HEIGHT")
    };
    let snapshot = next()?;
    let catalog = next()?;
    let config_dir = next()?;
    let pane = NodeId(next()?.to_string_lossy().parse()?);
    let width: u16 = next()?.to_string_lossy().parse()?;
    let height: u16 = next()?.to_string_lossy().parse()?;
    if args.next().is_some() || !(10..=500).contains(&width) || !(5..=200).contains(&height) {
        return Err("expected a viewport of 10–500 columns and 5–200 rows".into());
    }
    let source: Snapshot = serde_json::from_reader(BufReader::new(File::open(&snapshot)?))?;
    let catalog: ResourceCatalog = serde_json::from_reader(BufReader::new(File::open(catalog)?))?;
    let project = source
        .tree
        .project_ancestor(pane)
        .ok_or("pane has no project")?;
    let path = source
        .tree
        .get(project)
        .and_then(|node| node.project_path())
        .ok_or("missing project path")?;
    let resources = catalog
        .links
        .iter()
        .filter(|link| std::path::Path::new(&link.project_path) == path)
        .map(|link| link.resource_id.clone())
        .collect::<Vec<_>>();
    let name = snapshot
        .file_stem()
        .ok_or("missing session name")?
        .to_string_lossy()
        .into_owned();
    let mut app = App::new(name, std::env::current_dir()?);
    app.tree = source.tree;
    app.apply_ui_settings(config::load(&config_dir)?.ui);
    let clock = ilium_platform::resource_fs::resource_clock()?;
    app.receive_resource_catalog(
        catalog,
        ResourceClock {
            unix_millis: clock.unix_millis,
            monotonic_millis: clock.monotonic_millis,
            boot_id: clock.boot_id,
        },
        vec![],
        vec![],
        0,
    );
    app.set_screen_area(Rect::new(0, 0, width, height));
    app.focus_pane(pane);
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    let mut render = |app: &mut App, view: &str| -> Result<(), Box<dyn Error>> {
        terminal.draw(|frame| ui::draw(frame, app))?;
        let buffer = terminal.backend().buffer();
        let rows: Vec<_> = buffer
            .content
            .chunks_exact(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect();
        println!(
            "{}",
            json!({"type":"result","view":view,"width":width,"height":height,"rows":rows})
        );
        Ok(())
    };
    render(&mut app, "pane")?;
    for resource in resources {
        let view = resource.to_string();
        app.show_resource(project, resource);
        render(&mut app, &view)?;
    }
    Ok(())
}
