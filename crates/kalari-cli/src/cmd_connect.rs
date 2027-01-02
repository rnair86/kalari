//! `kalari connect <agent>` and `kalari disconnect <agent> --restore`.

use crate::adapters::{ConnectRequest, RestoreRequest, adapter_for};
use std::io::{BufRead, Write};

pub fn run_connect(
    agent: &str,
    request: &ConnectRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    adapter_for(agent)?.connect(request, input, output)
}

pub fn run_disconnect(
    agent: &str,
    restore: bool,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    if !restore {
        return Err(format!(
            "pass --restore to restore the saved configuration for {agent}"
        ));
    }
    match adapter_for(agent) {
        Ok(adapter) => adapter.disconnect_restore(request, input, output),
        Err(_) => crate::adapters::disconnect_unregistered_consumer(agent, request, input, output),
    }
}
