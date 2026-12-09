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

package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/url"
	"slices"
	"strconv"
	"strings"
)

// [start-cdxj]
// WriteCDXJ writes entries as a sorted CDXJ index: a SURT-formatted URL key,
// a 14-digit timestamp and a JSON block, one capture per line. Sorting is
// what makes the file useful: replay tools binary-search it by URL.
func WriteCDXJ(w io.Writer, filename string, entries []Entry) error {
	lines := make([]string, 0, len(entries))
	for _, e := range entries {
		fields := map[string]string{
			"url":      e.URL,
			"offset":   strconv.FormatUint(e.Offset, 10),
			"length":   strconv.FormatUint(e.Length, 10),
			"filename": filename,
		}
		if e.Mime != "" {
			fields["mime"] = e.Mime
		}
		if e.Status != 0 {
			fields["status"] = strconv.Itoa(e.Status)
		}
		if e.Digest != "" {
			fields["digest"] = e.Digest
		}
		block, err := json.Marshal(fields) // map keys come out sorted
		if err != nil {
			return err
		}
		lines = append(lines, fmt.Sprintf("%s %s %s", SURT(e.URL), e.Timestamp.UTC().Format("20060102150405"), block))
	}
	slices.Sort(lines)
	for _, line := range lines {
		if _, err := fmt.Fprintln(w, line); err != nil {
			return err
		}
	}
	return nil
}

// [end-cdxj]

// SURT turns a URL into the "Sort-friendly URI Reordering Transform" used as
// the key in CDX indexes: "http://www.Example.com/a?b=2&a=1" becomes
// "com,example)/a?a=1&b=2". Reversing the host puts all pages of a site, and
// of its subdomains, next to each other in a sorted file.
//
// This is a simplified version of the canonicalisation real indexers do, but
// it agrees with them on ordinary URLs. Like them, it lowercases the whole
// key, path and query included, and drops a trailing slash: a replay tool
// canonicalises the URL it looks up in the same way, and the "url" field of
// the entry keeps the capture's exact URL.
func SURT(raw string) string {
	u, err := url.Parse(raw)
	if err != nil || u.Host == "" {
		return strings.ToLower(raw)
	}
	host := strings.TrimPrefix(strings.ToLower(u.Hostname()), "www.")
	labels := strings.Split(host, ".")
	slices.Reverse(labels)
	key := strings.Join(labels, ",")
	if port := u.Port(); port != "" && !(port == "80" && u.Scheme == "http") && !(port == "443" && u.Scheme == "https") {
		key += ":" + port
	}
	path := strings.TrimSuffix(strings.ToLower(u.EscapedPath()), "/")
	if path == "" {
		path = "/"
	}
	key += ")" + path
	if u.RawQuery != "" {
		params := strings.Split(strings.ToLower(u.RawQuery), "&")
		slices.Sort(params)
		key += "?" + strings.Join(params, "&")
	}
	return key
}
