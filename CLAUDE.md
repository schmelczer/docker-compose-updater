# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Development Commands

### Build and Test
```bash
# Build the project
cargo build --release

# Run all tests
cargo test

# Run integration tests specifically
cargo test --test integration_tests

# Run with coverage (requires cargo-llvm-cov)
cargo llvm-cov --html
```

### Running the Application
```bash
# Run a one-time update
./target/release/docker-compose-updater --config ./config.yaml update

# Start the scheduler service
./target/release/docker-compose-updater --config ./config.yaml start

# Run from source in development
cargo run -- --config ./config.yaml update
cargo run -- --config ./config.yaml start
```

### Development Testing
```bash
# Validate with the included dry-run configuration from the repository root
cargo run -- --config ./demo-config.yaml update  # (demo-config.yaml has dry_run: true)
```

## Architecture Overview

The Rust service locates image tags in the original YAML, verifies the semantic effects of each update, and preserves comments and formatting.

### Core Components

- **`main.rs`**: Entry point with CLI argument parsing using clap. Supports `start` (scheduler) and `update` (one-time) commands.
- **`config.rs`**: Configuration management with support for multiple registries, update strategies, and image ignore patterns. Loads the path supplied with `--config`.
- **`compose/parser.rs`**: Parses YAML with `serde_yaml`, resolves merges, and reads or changes service image values.
- **`compose/updater.rs`**: Discovers files with `walkdir`, selects newer image tags, and coordinates atomic replacement of edited files.
- **`registry.rs`**: Container registry interaction for fetching available image versions. Supports Docker Hub, GitHub Container Registry, GitLab, and custom registries.
- **`scheduler.rs`**: Cron-based scheduling system for automatic updates. Runs health checks and reports status.
- **`health.rs`**: Axum routes for service availability and the last update result.

### Key Design Patterns

- **Configuration-driven**: All behavior controlled through `config.yaml` including paths, schedules, registries, and update strategies.
- **YAML values**: Updates parsed image properties and retains other values. The editor resolves aliases and merges to verify edits against the original source.
- **Flexible update strategies**: Supports `LatestPatchOfPreviousMinor` (the highest patch of the newest available release line below the latest published line) and `Latest`. Both only apply targets newer than the current version.
- **Registry abstraction**: Generic registry client that works with multiple container registries.
- **Image references**: Uses `oci-spec` to parse container image references.
- **Health monitoring**: Built-in health server for monitoring service status.

### Update Strategies

The system supports different update strategies defined in `config.rs`:
- `LatestPatchOfPreviousMinor` (default)
- `Latest`

### Configuration

- The container passes `/app/config/config.yaml` to `--config`
- Default configuration includes Docker Hub and GitHub Container Registry
- Environment variables like `GITHUB_TOKEN` are used for registry authentication
- Images can be ignored using patterns in the `ignore_images` configuration

### Testing

- Unit tests are embedded in each module using `#[cfg(test)]`
- Integration tests are in the `tests/` directory
- Uses `tempfile` for testing file operations
- Tests cover compose file parsing, image reference parsing, and scheduler creation
