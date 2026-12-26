# via_reorg

The [shared Bitcoin reader](../../../docs/adr/0011-shared-reader-in-via-reorg-with-copied-ldk-walk.md) belongs here,
without LDK or BDK dependencies. Keep comparisons pure. Match sparse rows by height and hash. Leave database access to
thin node adapters.
