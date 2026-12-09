.. _grpc-go:

Tutorial: Indexing WARC Files in Go
===================================

A WARC file is a long sequence of records. To find the capture of a particular URL, a replay tool such as `pywb
<https://github.com/webrecorder/pywb>`__ needs an *index* that says where each capture is stored. The usual format is
CDXJ, with one line per capture:

.. code-block:: text
   :class: wrap-lines

    nl,0900-hovenier)/gelderland/oosterbeek 20200808180209 {"digest":"AG6ZHIM4D2EBJ73SLIQAAGSACKXF3ZN2","filename":"warcfile.warc.gz","length":"5831","mime":"text/html","offset":"125552","status":"200","url":"http://0900-hovenier.nl/gelderland/oosterbeek/"}

The line starts with the URL in a sortable form, then the capture time, then a JSON block. The ``offset`` and
``length`` fields are what make it useful: seek to byte 125,552 of ``warcfile.warc.gz``, read 5,831 bytes, decompress
them, and you have that one record without reading the rest of the file.

In this tutorial we write ``warc-cdxj``, a Go program that builds such an index with the FastWARC gRPC service. An
index only needs record metadata, so the server can skip the payloads. What comes back is about a kilobyte and a half
per record for the sample archive, however large the records themselves are.

If you haven't read :ref:`grpc-manual` yet, start there. It explains the events a ``ParseWarc`` stream sends and the
``stream_pos`` field this program depends on. The complete program is in ``fastwarc-grpc/examples/go``, and the
listings below are cut from its source files.

.. contents:: On this page
   :local:
   :depth: 1


What You Need
-------------

* Go 1.26 or newer. The gRPC module requires it. If your Go is older, the ``go`` command downloads the right toolchain
  the first time you build.
* A running ``fastwarc-grpc`` server on ``localhost:50061``, see :ref:`grpc-manual`.
* A clone of the Resiliparse repository, for the proto files and sample archives.


Generating the Go Code
----------------------

Unlike the other tutorials, this one commits the generated code. A Go module should build with nothing but
``go build``, so we generate the client once and check it in. A ``go:generate`` comment records how to regenerate it:

.. literalinclude:: ../../../fastwarc-grpc/examples/go/internal/fastwarcpb/generate.go
   :language: go
   :start-at: // Package fastwarcpb
   :tab-width: 4
   :class: wrap-lines

The command is long because ``protoc-gen-go`` needs to know which Go package each proto file belongs to. Normally the
proto file says so with ``option go_package``, but FastWARC's proto files don't contain language-specific options. So
we pass the mapping with ``M`` flags: ``Mfastwarc/v1/warc.proto=example.com/warc-cdxj/internal/fastwarcpb`` puts the
code for that file in that package. Both files and both plugins need the mapping, which makes four flags.

To regenerate, install ``protoc`` and the two plugins, then run ``go generate``:

.. code-block:: bash

    go install google.golang.org/protobuf/cmd/protoc-gen-go@latest
    go install google.golang.org/grpc/cmd/protoc-gen-go-grpc@latest
    go generate ./...

``warc.pb.go`` and ``warc_service.pb.go`` contain the message types, and ``warc_service_grpc.pb.go`` the client. Being
under ``internal/``, they can't be imported by other modules, which suits a program.


Connecting
----------

``run`` in ``main.go`` is the program in outline: connect, open the file, index it, write the result. ``Index`` and
``WriteCDXJ`` are what the rest of this page builds.

.. literalinclude:: ../../../fastwarc-grpc/examples/go/main.go
   :language: go
   :start-after: // [start-run]
   :end-before: // [end-run]
   :tab-width: 4

``grpc.NewClient`` only prepares the connection. Nothing is dialled until the first call, so a wrong address shows up
there, as an ``Unavailable`` error. The credentials are called "insecure" because they mean plaintext, which is what
the server speaks.

gRPC-Go rejects incoming messages larger than 4 MiB unless told otherwise. We are going to ask the server for batches
of 256 events. Such a batch is normally a few hundred kilobytes, but WARC headers can be any size, so we allow 16 MiB.

The context carries a deadline, 30 minutes unless ``-timeout`` says otherwise. gRPC passes it on to the server, and
when it expires both sides give up and the call fails with ``DeadlineExceeded``. Without a deadline, a call that hangs
would keep its parser slot on the server until somebody noticed.


How the Index Is Built
----------------------

The server tells us where each record *starts*, in ``metadata.stream_pos``. It doesn't tell us where a record ends,
but a record ends exactly where the next one starts. So we keep the last indexed record "pending", and the next
record's position closes it. The last record in the file ends where the file ends.

.. mermaid::

    flowchart LR
        R1["request<br/>stream_pos 125082"] --> R2["response<br/>stream_pos 125552"]
        R2 --> R3["metadata<br/>stream_pos 131383"]
        R3 --> R4["request<br/>stream_pos 131808"]

These are the records around the Dutch capture from the top of this page. We only index the response, but the
metadata record after it gives us its length: 131,383 - 125,552 = 5,831 bytes.

``stream_pos`` counts the bytes *we* sent, so for a gzip file it is a position in the compressed file, which is what an
index needs. By convention, a WARC file is compressed one record per gzip member, so the range from one ``stream_pos``
to the next is a gzip member that can be decompressed on its own. An archive that was gzipped in one piece has no such
ranges, so an index can't give random access to it. Use one gzip member per record, or one frame per record for
Zstandard and LZ4.

This means we need to see *every* record, not just the ones we index. If the server filtered out request and metadata
records, we would lose the boundaries between them. So the config asks for all records, but no payloads:

.. literalinclude:: ../../../fastwarc-grpc/examples/go/index.go
   :language: go
   :start-after: // [start-config]
   :end-before: // [end-config]
   :tab-width: 4

Headers stay on, because the target URL and payload digest are WARC headers. A large ``response_batch_size`` packs many
small metadata events into each message.


Sending and Receiving at the Same Time
--------------------------------------

``Index`` starts the call and splits the work between two goroutines:

.. mermaid::

    flowchart LR
        F[(archive file)] --> UP[upload<br/>goroutine]
        UP -- "Send: config,<br/>chunks, CloseSend" --> S[(fastwarc-grpc)]
        S -- "Recv: events" --> RX["Index<br/>(receiving loop)"]
        RX --> E[index entries]
        UP -. "cancel() if the<br/>file can't be read" .-> S

.. literalinclude:: ../../../fastwarc-grpc/examples/go/index.go
   :language: go
   :start-after: // [start-index]
   :end-before: // [end-index]
   :tab-width: 4

A gRPC-Go stream can be shared by two goroutines, as long as only one calls ``Send`` and only one calls ``Recv``. So
one goroutine uploads the file while the other reads the results. Doing both in one goroutine, sending everything
first and reading afterwards, deadlocks once the file is large enough to fill the flow-control windows in both
directions: the server can't send until we read, and won't read until it can send.

``defer cancel()`` cancels the call however ``Index`` returns, which also unblocks the upload goroutine if it is stuck
in ``Send``. The upload goroutine cancels the context too when it can't read the input. The server has no way to know
that the rest of the archive isn't coming, and would hold the parser slot until the deadline.

The Upload
^^^^^^^^^^

.. literalinclude:: ../../../fastwarc-grpc/examples/go/index.go
   :language: go
   :start-after: // [start-upload]
   :end-before: // [end-upload]
   :tab-width: 4

In Go, flow control needs no extra code: ``Send`` blocks until gRPC's window has room. A slow server slows the loop
down, and memory use stays at one buffer.

When the call is already over, ``Send`` returns ``io.EOF``, and the actual reason, such as a fatal error in the
archive, only comes from ``Recv``. So the upload stops quietly and leaves the error to the receiving side.
``CloseSend`` at the end is the half-close that tells the server the archive is complete.

We also count the bytes we send. The total is the file size, which we need for the length of the last record, and it
works for input we can't ``Stat``, such as a pipe.

The Receiving Loop
^^^^^^^^^^^^^^^^^^

.. literalinclude:: ../../../fastwarc-grpc/examples/go/index.go
   :language: go
   :start-after: // [start-receive]
   :end-before: // [end-receive]
   :tab-width: 4

``Recv`` returns ``io.EOF`` when the server finished normally, and any other error when the call failed. Each message
is either one event or a ``batch``. A type switch on ``GetKind()`` tells the events apart, because gRPC-Go represents a
protobuf ``oneof`` as an interface with one wrapper type per member.

``boundary`` implements the idea from above. If the next offset stays the same or goes backwards, we fail instead of
writing an unusable index. A recoverable ``record_error`` is also a boundary, because the record the server couldn't
parse still takes up bytes in the file. Without it, the record before would claim those bytes. A
non-recoverable error means the file is broken from there on, and half an index is worse than none, so we fail. The
error has no position of its own, so the message names the last record the server could read.

One kind of damage gets past this loop. If the archive ends in the middle of its last record, the server reports
nothing when payloads are off, and the index gets an entry for a record that isn't all there. :ref:`grpc-errors` in the
manual explains why, and how to check an archive you don't trust.

Building an Entry
^^^^^^^^^^^^^^^^^

.. literalinclude:: ../../../fastwarc-grpc/examples/go/index.go
   :language: go
   :start-after: // [start-entry]
   :end-before: // [end-entry]
   :tab-width: 4

The date, HTTP content type and status line come from the parsed metadata. The URL and digest come from the WARC
headers, which are raw bytes. ``string(...)`` is safe for any bytes, because Go strings may hold arbitrary bytes.
Revisit records, which deduplicating crawlers write in place of a repeated capture, usually have no content type, so we
give them the conventional ``warc/revisit``.

An entry needs a capture time. A record whose ``WARC-Date`` is missing or unreadable has none, so the receiving loop
leaves it out and says so on standard error. Its position still marks where the record before it ends.


Writing the CDXJ File
---------------------

.. literalinclude:: ../../../fastwarc-grpc/examples/go/cdxj.go
   :language: go
   :start-after: // [start-cdxj]
   :end-before: // [end-cdxj]
   :tab-width: 4

The first field is the URL in SURT form (Sort-friendly URI Reordering Transform): ``http://www.example.com/page``
becomes ``com,example)/page``. With the host reversed, all pages of a site and its subdomains sort next to each other,
so a lookup by URL prefix is a binary search.

The key is all lower case, path and query included, and has no trailing slash, so ``/Index/`` and ``/index`` share a
key. That is how pywb and other replay tools build their keys, and they canonicalise the URL they look up in the same
way. The exact URL of the capture stays in the ``url`` field. The example's ``SURT`` function handles ordinary URLs.
Real indexers canonicalise a few more unusual cases.

We sort in memory, which is fine for one WARC file. For a whole crawl, write unsorted lines and sort them with
``LC_ALL=C sort`` (so the order is by byte), or merge per-file indexes.


Trying It Out
-------------

.. code-block:: console

    $ go build -o warc-cdxj .
    $ ./warc-cdxj ../../../test-data/warcfile.warc.gz > warcfile.cdxj
    $ grep -c . warcfile.cdxj
    16

To check the index, take the line for ``http://0900-hovenier.nl/gelderland/oosterbeek/`` from the top of this page,
cut out the bytes it points to, and decompress them:

.. code-block:: console

    $ tail -c +125553 ../../../test-data/warcfile.warc.gz | head -c 5831 | gunzip | head -4
    WARC/1.0
    WARC-Type: response
    WARC-Date: 2020-08-08T18:02:09Z
    WARC-Record-ID: <urn:uuid:2be52b4e-8dbf-4d7e-8050-990fcfdeab0b>

``tail -c +N`` counts from 1, hence 125,553 for offset 125,552. That is the right record. It doesn't prove the length,
though, because ``head -4`` stops ``gunzip`` long before the end. For that, let it read everything:

.. code-block:: console

    $ tail -c +125553 ../../../test-data/warcfile.warc.gz | head -c 5831 | gunzip > /dev/null && echo ok
    ok

A length that is too short or too long ends in the middle of a gzip member, and ``gunzip`` fails with "unexpected end
of file".

Indexing is fast because the server only sends metadata. In our test, a 39 MiB archive (300 copies of the sample) with
4,800 captures took a third of a second on a four-core virtual machine.

Errors look like this:

.. code-block:: console

    $ ./warc-cdxj -server localhost:1 ../../../test-data/warcfile.warc.gz
    warc-cdxj: rpc error: code = Unavailable desc = connection error: ...
    $ echo junk > junk.warc && ./warc-cdxj junk.warc
    warc-cdxj: archive is broken at its start: Invalid WARC header


Testing Against the Real Server
-------------------------------

The tests use the standard Go tooling and need the server:

.. code-block:: bash

    FASTWARC_SERVER=localhost:50061 go test ./...

An indexer is only as good as its offsets, so the main tests check every entry against the file. In the gzip file,
each ``offset`` and ``length`` must cover exactly one complete gzip member holding the ``response`` record for the
right URL, and the next byte must start another member. In the uncompressed file, each range must start with
``WARC/1.`` and end where the next record starts. Another test indexes the archive uncompressed and compressed with
gzip, Zstandard and LZ4, and expects the same captures each time.

A separate test gzips the same archive in one piece and checks that the indexer rejects the unusable offsets.

``TestInputErrorCancelsTheCall`` feeds the indexer a reader that fails halfway, like a dropped download, and expects
the download error back quickly. Without the ``cancel()`` in the upload goroutine, the test hangs until its 10-second
deadline and fails. That hang is the stuck parser slot the cancel prevents.

Two more tests break an archive on purpose, once in its first record and once half way through, and check that the
error says how far the readable part went.


Where to Go From Here
---------------------

* **Many files at once.** Index a directory with a pool of goroutines, one call each. Keep the pool smaller than the
  server's parser limit (32 by default), or retry ``RESOURCE_EXHAUSTED``.
* **Files on the server.** If the WARC files are on the gRPC server's machine, enable local files there and set
  ``ArchivePath`` in the config instead of uploading. Since nothing is uploaded, you then need the file size from
  somewhere else for the last record.
* **Retries.** Indexing changes nothing on the server, so a call that fails with ``Unavailable`` or
  ``ResourceExhausted`` can be run again from the start of the file. Wait a little longer before each attempt.
* **A deadline that fits.** Thirty minutes is a guess. If you know how large your files are, set ``-timeout`` to match,
  so a call that hangs gives up sooner.
