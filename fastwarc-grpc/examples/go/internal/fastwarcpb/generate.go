// Copyright 2026 Kristian Rickert
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Package fastwarcpb holds the Go code generated from fastwarc-grpc's proto
// files. Regenerate it with "go generate ./..." (needs protoc, protoc-gen-go
// and protoc-gen-go-grpc on the PATH).
//
// The proto files don't set a go_package option, so we tell protoc-gen-go
// which Go package each file belongs to with the M flags below.
package fastwarcpb

//go:generate protoc -I ../../../../proto --go_out=../.. --go_opt=module=example.com/warc-cdxj --go_opt=Mfastwarc/v1/warc.proto=example.com/warc-cdxj/internal/fastwarcpb --go_opt=Mfastwarc/v1/warc_service.proto=example.com/warc-cdxj/internal/fastwarcpb --go-grpc_out=../.. --go-grpc_opt=module=example.com/warc-cdxj --go-grpc_opt=Mfastwarc/v1/warc.proto=example.com/warc-cdxj/internal/fastwarcpb --go-grpc_opt=Mfastwarc/v1/warc_service.proto=example.com/warc-cdxj/internal/fastwarcpb fastwarc/v1/warc.proto fastwarc/v1/warc_service.proto
