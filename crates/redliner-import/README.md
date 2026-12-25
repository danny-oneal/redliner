# redliner-import

Drafts a [Redliner](https://github.com/danny-oneal/redliner) load-test config
from what a service already describes: one scenario per GraphQL Query field (via
live introspection), or one per OpenAPI 3.x / Swagger 2.0 operation. It only
writes YAML; it never fires load.

```bash
cargo install redliner-import redliner --locked

redliner-import graphql https://staging.example.com/graphql -o redliner.yaml
redliner-import openapi ./openapi.yaml --base-url https://staging.example.com -o redliner.yaml
redliner --config redliner.yaml --validate
```

The draft is a starting point to review, not a finished benchmark:

- **Placeholders are marked** with `# TODO: real values` where the schema has no
  example, default or enum to use.
- **Safe by default.** OpenAPI `POST`/`PUT`/`PATCH`/`DELETE` operations are
  commented out unless you pass `--include-unsafe`. GraphQL mutations are listed
  in the notes, not scaffolded.
- **Secrets stay out of the file.** `-H "Name: value"` and `--bearer-env VAR`
  authenticate the schema fetch; the draft records header names and the
  variable's name, never a value.

See the [main README](https://github.com/danny-oneal/redliner#scaffold-a-config-from-a-schema)
for the details.
