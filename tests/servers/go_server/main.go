package main

import (
	"fmt"
	"net/http"
	"os"
	"strconv"
	"time"
)

func main() {
	version := os.Args[1]
	addr := ":8000"
	if len(os.Args) > 2 {
		addr = os.Args[2]
	}
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/slow" {
			secs, _ := strconv.ParseFloat(r.URL.Query().Get("s"), 64)
			if secs == 0 {
				secs = 3
			}
			fmt.Fprintf(w, "%s slow start\n", version)
			w.(http.Flusher).Flush()
			end := time.Now().Add(time.Duration(secs * float64(time.Second)))
			for time.Now().Before(end) {
				time.Sleep(100 * time.Millisecond)
				fmt.Fprint(w, ".")
				w.(http.Flusher).Flush()
			}
			fmt.Fprintf(w, "\n%s slow done\n", version)
			return
		}
		fmt.Fprintf(w, "%s\n", version)
	})
	fmt.Printf("%s pid %d serving on %s\n", version, os.Getpid(), addr)
	if err := http.ListenAndServe(addr, nil); err != nil {
		fmt.Println(err)
		os.Exit(1)
	}
}
