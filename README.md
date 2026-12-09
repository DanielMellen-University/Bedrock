# Bedrock

**Status: in development.**

Bedrock is a small relational database written in Rust that you link into a program, the way SQLite works, plus a command-line shell for typing SQL. Data lives on disk in a B-tree, and a write-ahead log keeps a crash or power cut from leaving the file half-written. It will also become the storage layer for [Ballot](https://github.com/DanielMellen-University/Ballot), a Raft key-value store.

- [DESIGN.md](DESIGN.md) explains the locked decisions and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features to build.

## Build and test

```sh
cargo build
cargo test
```

## License

MIT
