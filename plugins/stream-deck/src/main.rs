use anyhow::Result;
use corvid_stream_deck::protocol::LaunchArgs;
use corvid_stream_deck::runtime::run_plugin;

fn main() -> Result<()> {
    let args = LaunchArgs::parse_from(std::env::args())?;
    run_plugin(args)
}
