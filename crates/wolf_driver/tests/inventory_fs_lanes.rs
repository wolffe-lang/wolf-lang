//! Prediction: a compiler with bounded path streams but without inventory
//! calls rejects each inventory witness by its missing builtin name. Existing
//! metadata truth remains green. Once implemented, the inventory admits before
//! copying, counts every host record against its scan limit, preserves byte
//! names and held-directory identity, and checks component identity without
//! following final links. Independent cursor offsets use a portable fixture;
//! invalid UTF-8 coverage reports an explicit filesystem admission refusal.
//! Native, release and checked execution must agree on every served row. A
//! one-past admission mutation must fail the entry-limit witness by name.
