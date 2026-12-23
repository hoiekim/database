// The Go client's side of bench/clients/across.py: the client is the
// module the go.mod beside this file is pointed at.
package main

import (
	"context"
	"fmt"
	"os"
	"slices"
	"strconv"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

func main() {
	ctx := context.Background()
	port, runs, warm, shape := os.Args[1], atoi(os.Args[2]), atoi(os.Args[3]), os.Args[4]
	db, err := database.Connect(ctx, "database://bank:secret@127.0.0.1:"+port)
	if err != nil {
		panic(err)
	}
	defer db.Close()
	ids := []int{1}
	if shape == "two" {
		ids = []int{1, 2}
	}
	work := func(tx *database.Transaction) error {
		for _, id := range ids {
			if _, _, err := tx.Get(ctx, "accounts", id); err != nil {
				return err
			}
		}
		for _, id := range ids {
			if _, err := tx.Update(ctx, database.UpdateTable("accounts").Key(id).Set("balance", database.Col("balance").Add(1))); err != nil {
				return err
			}
		}
		return nil
	}
	for range warm {
		if err := db.Transaction(ctx, work); err != nil {
			panic(err)
		}
	}
	times := make([]float64, 0, runs)
	for range runs {
		start := time.Now()
		if err := db.Transaction(ctx, work); err != nil {
			panic(err)
		}
		times = append(times, float64(time.Since(start).Nanoseconds())/1000)
	}
	slices.Sort(times)
	fmt.Printf("%.1f %.1f\n", times[len(times)/2], times[len(times)*99/100])
}

func atoi(s string) int {
	n, err := strconv.Atoi(s)
	if err != nil {
		panic(err)
	}
	return n
}
