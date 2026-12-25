# redliner-volley

The load-generation engine behind
[Redliner](https://github.com/danny-oneal/redliner): it fires HTTP requests at a
paced rate and streams back one result per request. It knows nothing about
config files or protocols. To load-test a service from the command line, install
[`redliner`](https://crates.io/crates/redliner) instead.

```bash
cargo add redliner-volley
```

## The pieces

- `Attacker` fires requests and caps how many are in flight (`max_workers`).
- A `Targeter` fills in each request.
- A `Pacer` decides when each one fires: `ConstantPacer`, `PoissonPacer`
  (seeded random arrivals) or `LinearPacer` (ramp), or your own.
- `Metrics` summarizes results, with latency percentiles.

## Example

Fire 50 requests per second at one URL for 10 seconds, on a tokio runtime:

```rust,no_run
use std::sync::Arc;
use std::time::Duration;
use redliner_volley::{Attacker, AttackerConfig, ConstantPacer, Error, Target, Targeter};

struct Health;

impl Targeter for Health {
    fn target(&self, _seq: u64, t: &mut Target) -> Result<(), Error> {
        t.url = "http://localhost:8080/health".to_string(); // method defaults to GET
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let attacker = Attacker::new(AttackerConfig::default())?;
    let pacer = Arc::new(ConstantPacer { freq: 50, per: Duration::from_secs(1) });

    let mut results = attacker.attack(Arc::new(Health), pacer, Duration::from_secs(10), "health".into());
    while let Some(r) = results.recv().await {
        println!("{} {:?}", r.code, r.latency);
    }
    Ok(())
}
```
