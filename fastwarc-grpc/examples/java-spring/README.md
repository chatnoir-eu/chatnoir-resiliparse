# WARC text pipeline (Java, Spring Boot)

A Spring Boot service that streams a WARC upload through fastwarc-grpc's `ParseWarc` call, extracts the text of each
page with Apache Tika and detects its language with Apache OpenNLP. The tutorial in the Resiliparse manual,
`docs/man/grpc/java-spring.rst`, explains the code step by step.

```sh
# 1. start the server (repository root)
cargo build --release -p fastwarc-grpc && ./target/release/fastwarc-grpc

# 2. run the app (this directory)
./mvnw spring-boot:run

# 3. send it an archive
curl -s -H 'Content-Type: application/octet-stream' \
  --data-binary @../../../test-data/warcfile.warc.gz localhost:8080/analyze
```

`./mvnw verify` runs the integration tests against the server. Set `FASTWARC_TARGET=static://host:port` if it isn't on
`localhost:50061`.

Requires JDK 21 or newer. Maven is not needed: `./mvnw` (the Maven Wrapper) downloads Maven 3.9.16 on first use. The
proto files are compiled from `../../proto`, so build inside a clone of the repository.
