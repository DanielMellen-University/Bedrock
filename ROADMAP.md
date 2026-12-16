# Bedrock roadmap

Pace: as fast as possible while keeping quality checked.

## M1. Storage core (done)

Design doc, database file format, pager, buffer pool, and B-tree lookup and insert.

Done when a table stored as a B-tree survives closing and reopening the file.

## M2. Changes and recovery (done)

B-tree delete and splits, write-ahead log, crash recovery.

Done when killing the process mid-write and reopening gives only committed data.

## M3. SQL front end (done)

SQL lexer and parser, catalog, basic statements, CLI shell.

Done when CREATE, INSERT, SELECT WHERE, UPDATE and DELETE work from the shell.

## M4. Queries, concurrency and v1.0 (done)

Indexes, joins, aggregates, one writer with many readers, docs, v1.0.

Done when join and GROUP BY queries give correct results while readers run alongside a writer.

## Later. MVCC (done)

Snapshot reads through page versions, in `bedrock::mvcc`.

Done when a reader keeps seeing its snapshot while a writer commits newer rows.
