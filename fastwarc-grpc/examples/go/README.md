# warc-cdxj (Go)

Builds a sorted CDXJ index of a WARC file using fastwarc-grpc. The tutorial in the Resiliparse manual,
`docs/man/grpc/go.rst`, explains the code step by step.
For compressed archives, use one gzip member or one compression frame per WARC record.

```sh
# 1. start the server (repository root)
cargo build --release -p fastwarc-grpc && ./target/release/fastwarc-grpc

# 2. build and run (this directory)
go build -o warc-cdxj .
./warc-cdxj ../../../test-data/warcfile.warc.gz > warcfile.cdxj
```

`go test ./...` runs the end-to-end tests against the server. Set `FASTWARC_SERVER=host:port` if it isn't on
`localhost:50061`.

Requires Go 1.26 or newer. An older `go` command downloads 1.26 by itself. The generated gRPC code in
`internal/fastwarcpb` is checked in, so building needs nothing else. To regenerate it after a proto change, install
`protoc`, `protoc-gen-go` and `protoc-gen-go-grpc`, then run `go generate ./...`.
