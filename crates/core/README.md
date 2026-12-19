# sc-core

Platform-neutral domain types, versioned event schema, timeouts/limits, server state machines, setup expiry checks, and connector traits (`CatalogSource`, `Publisher`, `OrderSource`).

Nothing in this crate may depend on Shoptet, Shopify, or any specific storefront platform.

## How to run

`sc-core` is a library crate used by every service in the workspace.

## How to test

```sh
cargo test -p sc-core
```
