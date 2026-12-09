/*
 * Copyright 2026 Kristian Rickert
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package org.example.warcpipeline;

import com.google.protobuf.ByteString;
import fastwarc.v1.Warc.RecordMetadata;
import fastwarc.v1.WarcServiceGrpc;
import fastwarc.v1.WarcServiceOuterClass.ParseWarcConfig;
import fastwarc.v1.WarcServiceOuterClass.ParseWarcRequest;
import fastwarc.v1.WarcServiceOuterClass.ParseWarcResponse;
import fastwarc.v1.WarcServiceOuterClass.RecordError;
import io.grpc.Status;
import io.grpc.stub.ClientCallStreamObserver;
import io.grpc.stub.ClientResponseObserver;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.time.Duration;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.stereotype.Component;

/**
 * Sends an archive to fastwarc-grpc's ParseWarc call and hands back whole
 * records.
 *
 * <p>ParseWarc is bidirectional: we upload the archive in chunks while the
 * server is already streaming parsed records back. This class takes care of
 * both directions so the rest of the application only sees
 * {@link WarcRecord}s.
 */
@Component
public class WarcRecordStream {

    /** Callbacks for one parse. Both run on a gRPC thread, one at a time. */
    public interface Listener {
        void onRecord(WarcRecord record) throws Exception;

        void onRecordError(RecordError error) throws Exception;
    }

    // Upload chunk size. The server doesn't care how the archive is sliced,
    // so this only trades message count against memory.
    private static final int UPLOAD_CHUNK_BYTES = 256 * 1024;

    private final WarcServiceGrpc.WarcServiceStub stub;
    private final Duration callTimeout;

    // Spring Boot builds this stub for us from @ImportGrpcClients and the
    // "fastwarc" channel in application.yaml.
    public WarcRecordStream(WarcServiceGrpc.WarcServiceStub stub,
                            @Value("${warc-pipeline.call-timeout}") Duration callTimeout) {
        this.stub = stub;
        this.callTimeout = callTimeout;
    }

    /**
     * Streams {@code archive} through the server, calling {@code listener}
     * for every record and every recoverable error. Returns when the server
     * has finished. Throws {@link io.grpc.StatusRuntimeException} if the call
     * itself fails.
     */
    // [start-parse]
    public void parse(InputStream archive, ParseWarcConfig config,
                      long maxPayloadBytes, Listener listener)
            throws IOException, InterruptedException {
        Call call = new Call(listener, maxPayloadBytes);
        // A deadline makes sure a stalled call gives its parser slot back
        // on the server eventually, even if nobody notices the stall.
        stub.withDeadlineAfter(callTimeout.toMillis(), TimeUnit.MILLISECONDS).parseWarc(call);
        call.upload(archive, config);
        call.awaitFinish();
    }
    // [end-parse]

    /**
     * One ParseWarc call. It plays two parts: it is the observer gRPC calls
     * with each response, and it drives the request side through the
     * {@link ClientCallStreamObserver} gRPC hands us in beforeStart.
     */
    private static final class Call
            implements ClientResponseObserver<ParseWarcRequest, ParseWarcResponse> {

        private final Listener listener;
        private final long maxPayloadBytes;
        private final CountDownLatch finished = new CountDownLatch(1);
        private final Object readiness = new Object();

        private ClientCallStreamObserver<ParseWarcRequest> requests;
        private volatile Throwable failure;

        // The record currently being assembled, between record_start and record_end.
        private RecordMetadata metadata;
        private ByteArrayOutputStream payload;
        private boolean truncated;
        private boolean aborted;

        Call(Listener listener, long maxPayloadBytes) {
            this.listener = listener;
            this.maxPayloadBytes = maxPayloadBytes;
        }

        // ---- request side -------------------------------------------------

        // [start-before-start]
        @Override
        public void beforeStart(ClientCallStreamObserver<ParseWarcRequest> requests) {
            this.requests = requests;
            // gRPC calls this whenever the transport can take more data.
            // We just wake up the uploading thread.
            requests.setOnReadyHandler(() -> {
                synchronized (readiness) {
                    readiness.notifyAll();
                }
            });
        }
        // [end-before-start]

        // [start-upload]
        void upload(InputStream archive, ParseWarcConfig config)
                throws IOException, InterruptedException {
            // The first message must be the config, and only the first.
            requests.onNext(ParseWarcRequest.newBuilder().setConfig(config).build());

            byte[] buffer = new byte[UPLOAD_CHUNK_BYTES];
            try {
                int n;
                while ((n = archive.readNBytes(buffer, 0, buffer.length)) > 0) {
                    if (!awaitReady()) {
                        return; // the call already ended; awaitFinish() reports why
                    }
                    requests.onNext(ParseWarcRequest.newBuilder()
                            .setChunk(ByteString.copyFrom(buffer, 0, n))
                            .build());
                }
            } catch (IOException e) {
                // We couldn't read our own input. Tell the server to stop
                // instead of letting it wait for bytes that will never come.
                requests.cancel("client could not read the archive", e);
                throw e;
            }
            // Half-close: "that was the whole archive". The server finishes
            // parsing and then completes the response stream.
            requests.onCompleted();
        }

        /**
         * Blocks until gRPC is willing to buffer another message. Without
         * this, onNext would happily queue the whole archive in memory if the
         * server (or the network) is slower than our input.
         */
        private boolean awaitReady() throws InterruptedException {
            synchronized (readiness) {
                while (!requests.isReady()) {
                    if (finished.getCount() == 0) {
                        return false;
                    }
                    // The timeout is only a safety net: should a wake-up ever
                    // be missed, we look again after a tenth of a second.
                    readiness.wait(100);
                }
            }
            return finished.getCount() > 0;
        }
        // [end-upload]

        void awaitFinish() throws InterruptedException {
            finished.await();
            if (failure != null) {
                throw Status.fromThrowable(failure).asRuntimeException();
            }
        }

        // ---- response side ------------------------------------------------

        // [start-on-next]
        @Override
        public void onNext(ParseWarcResponse response) {
            // With response_batch_size > 0 the server packs several events
            // into one message. Unpacking here means the rest of the code
            // doesn't care which mode the server is in.
            if (response.hasBatch()) {
                response.getBatch().getItemsList().forEach(this::handle);
            } else {
                handle(response);
            }
        }

        private void handle(ParseWarcResponse event) {
            try {
                switch (event.getKindCase()) {
                    case RECORD_START -> {
                        metadata = event.getRecordStart().getMetadata();
                        payload = new ByteArrayOutputStream();
                        truncated = false;
                        aborted = false;
                    }
                    case PAYLOAD_CHUNK -> append(event.getPayloadChunk().getData());
                    case RECORD_END -> {
                        // A record whose payload failed half way is closed with
                        // a record_end too. Its error was already reported.
                        if (!aborted) {
                            listener.onRecord(new WarcRecord(metadata, payload.toByteArray(), truncated));
                        }
                        metadata = null;
                        payload = null;
                    }
                    case RECORD_ERROR -> {
                        if (metadata != null) {
                            aborted = true; // error inside an open record
                        }
                        listener.onRecordError(event.getRecordError());
                    }
                    default -> throw new IllegalStateException("unexpected event " + event.getKindCase());
                }
            } catch (Exception e) {
                // Throwing from onNext makes gRPC cancel the call, and the
                // cause shows up in onError. That's the behaviour we want.
                throw new RuntimeException(e);
            }
        }
        // [end-on-next]

        private void append(ByteString data) throws IOException {
            long room = maxPayloadBytes - payload.size();
            if (room <= 0) {
                truncated = true;
                return;
            }
            if (data.size() > room) {
                data = data.substring(0, (int) room);
                truncated = true;
            }
            data.writeTo(payload);
        }

        @Override
        public void onError(Throwable t) {
            failure = t;
            finished.countDown();
            wakeUploader();
        }

        @Override
        public void onCompleted() {
            finished.countDown();
            wakeUploader();
        }

        private void wakeUploader() {
            synchronized (readiness) {
                readiness.notifyAll();
            }
        }
    }
}
