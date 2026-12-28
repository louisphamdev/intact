//go:build parity || parity_parts

package servertools

import "net"

// These open the unexported parts of the package to cmd/parity.

func ParityHTMLToText(page string) (string, string) { return htmlToText(page) }

func ParityCheckURL(raw string, cfg FetchConfig) string {
	if _, err := checkURL(raw, cfg); err != nil {
		return err.Error()
	}
	return ""
}

func ParityPublicIP(s string) bool {
	ip := net.ParseIP(s)
	return ip != nil && publicIP(ip)
}

func ParityTextual(mt string) bool { return textual(mt) }

func ParitySearchable(def map[string]any) string { return searchableOf(def).text }

func ParitySearch(defs []map[string]any, query string, limit int, regex bool) ([]string, error) {
	items := make([]searchable, 0, len(defs))
	for _, d := range defs {
		items = append(items, searchableOf(d))
	}
	if regex {
		return regexSearch(items, query, limit)
	}
	return bm25Search(items, query, limit)
}
