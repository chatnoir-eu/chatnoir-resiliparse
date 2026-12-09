# warc-summary (Node.js, TypeScript)

A command-line tool that streams a WARC file through fastwarc-grpc's `ParseWarc` call and prints one line per record.
The tutorial in the Resiliparse manual, `docs/man/grpc/node.rst`, explains the code step by step.

```sh
# 1. start the server (repository root)
cargo build --release -p fastwarc-grpc && ./target/release/fastwarc-grpc

# 2. install and generate the TypeScript types (this directory)
npm install

# 3. run it
node src/cli.ts --types response --titles ../../../test-data/warcfile.warc.gz
```

`npm test` runs the end-to-end tests against the server, and `npm run check` type-checks. Set
`FASTWARC_SERVER=host:port` if the server isn't on `localhost:50061`.

Requires Node.js 22.18 or newer, which runs TypeScript files directly. The proto files are loaded from
`../../proto`, so run it inside a clone of the repository.
