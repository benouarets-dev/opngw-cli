// The Go API of opngw dev's integration test: built and run by the go preset's local steps; it
// uses the bindings RPC directly (no SDK) and consumes the queue jobs.
package main

import (
	"encoding/json"
	"io"
	"net/http"
	"os"
	"strings"
)

func kv(method, key, value string) (string, error) {
	req, err := http.NewRequest(method, os.Getenv("OPNGW_BINDINGS_URL")+"/v1/kv/cache/values/"+key, strings.NewReader(value))
	if err != nil {
		return "", err
	}
	res, err := http.DefaultClient.Do(req)
	if err != nil {
		return "", err
	}
	defer res.Body.Close()
	body, _ := io.ReadAll(res.Body)
	return string(body), nil
}

func main() {
	token := "Bearer " + os.Getenv("OPNGW_INVOCATION_TOKEN")
	http.HandleFunc("/go", func(w http.ResponseWriter, r *http.Request) {
		io.WriteString(w, os.Getenv("GREETING"))
	})
	http.HandleFunc("/go/kv", func(w http.ResponseWriter, r *http.Request) {
		if _, err := kv(http.MethodPut, "fromgo", "gopher"); err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		value, _ := kv(http.MethodGet, "fromgo", "")
		io.WriteString(w, value)
	})
	http.HandleFunc("/.opngw/v1/queue", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != token {
			http.Error(w, "forbidden", 403)
			return
		}
		var batch struct {
			Messages []struct {
				ID   string          `json:"id"`
				Body json.RawMessage `json:"body"`
			} `json:"messages"`
		}
		json.NewDecoder(r.Body).Decode(&batch)
		ack := []string{}
		for _, m := range batch.Messages {
			ack = append(ack, m.ID)
			kv(http.MethodPut, "queued", string(m.Body))
		}
		json.NewEncoder(w).Encode(map[string]any{"ack": ack, "retry": []any{}})
	})
	http.ListenAndServe("127.0.0.1:"+os.Getenv("PORT"), nil)
}
