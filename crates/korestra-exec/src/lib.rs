// SPDX-License-Identifier: Apache-2.0
//! What touches the machine a piece of work runs on: running a command with
//! a time limit and killing its process group ([`exec`]), one GET of a web
//! address that may be reached ([`web`]), and what an `mcpServers` entry is
//! ([`mcp`]). The server uses it for what it runs itself; another program
//! that runs work for it uses the same code, so both agree on the shapes.

pub mod exec;
pub mod mcp;
pub mod web;
