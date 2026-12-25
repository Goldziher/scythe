package main

import (
	"context"
	"encoding/json"
	"time"
	"fmt"
	"os"
	"path/filepath"
	"runtime"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/shopspring/decimal"

	queries "scythe-integration/go-pgx/generated"
)

var passed int
var failed int

func pass(name string) {
	fmt.Printf("PASS: %s\n", name)
	passed++
}

func fail(name string, err error) {
	fmt.Printf("FAIL: %s - %v\n", name, err)
	failed++
}

func assertf(name string, condition bool, format string, args ...interface{}) bool {
	if !condition {
		fail(name, fmt.Errorf(format, args...))
		return false
	}
	return true
}

func main() {
	databaseURL := os.Getenv("DATABASE_URL")
	if databaseURL == "" {
		fmt.Fprintln(os.Stderr, "DATABASE_URL environment variable is required")
		os.Exit(1)
	}

	ctx := context.Background()

	pool, err := pgxpool.New(ctx, databaseURL)
	if err != nil {
		fmt.Fprintf(os.Stderr, "failed to connect to database: %v\n", err)
		os.Exit(1)
	}
	defer pool.Close()

	if err := runMigration(ctx, pool); err != nil {
		fmt.Fprintf(os.Stderr, "failed to run migration: %v\n", err)
		os.Exit(1)
	}

	testCreateUser(ctx, pool)
	testGetUserById(ctx, pool)
	testUpdateUserEmail(ctx, pool)
	testCreateOrder(ctx, pool)
	testGetOrdersByUser(ctx, pool)
	testGetOrderTotal(ctx, pool)
	testListActiveUsers(ctx, pool)
	testGetUserOrders(ctx, pool)
	testCountUsersByStatus(ctx, pool)
	testSearchUsers(ctx, pool)
	testDeleteOrdersByUser(ctx, pool)
	testGetUserProfile(ctx, pool)
	testRoundTripUserAddress(ctx, pool)
	testListParams(ctx, pool)
	testRuntimeChecks(ctx, pool)
	testDeleteUser(ctx, pool)

	fmt.Printf("\nResults: %d passed, %d failed\n", passed, failed)
	if failed > 0 {
		os.Exit(1)
	}
	fmt.Println("ALL TESTS PASSED")
}

func runMigration(ctx context.Context, pool *pgxpool.Pool) error {
	_, thisFile, _, _ := runtime.Caller(0)
	schemaPath := filepath.Join(filepath.Dir(thisFile), "../sql/pg", "schema.sql")

	schema, err := os.ReadFile(schemaPath)
	if err != nil {
		return fmt.Errorf("reading schema file at %s: %w", schemaPath, err)
	}

	dropSQL := `
		DROP TABLE IF EXISTS user_tags CASCADE;
		DROP TABLE IF EXISTS tags CASCADE;
		DROP TABLE IF EXISTS orders CASCADE;
		DROP TABLE IF EXISTS users CASCADE;
		DROP TYPE IF EXISTS user_status CASCADE;
		DROP TYPE IF EXISTS user_address CASCADE;
	`
	if _, err := pool.Exec(ctx, dropSQL); err != nil {
		return fmt.Errorf("dropping tables: %w", err)
	}

	if _, err := pool.Exec(ctx, string(schema)); err != nil {
		return fmt.Errorf("creating schema: %w", err)
	}

	return nil
}

// Store user IDs for cross-test use
var createdUserID int32

func testCreateUser(ctx context.Context, pool *pgxpool.Pool) {
	name := "CreateUser"
	email := "alice@example.com"
	user, err := queries.CreateUser(ctx, pool, "Alice", &email, queries.UserStatusActive)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, user.Name == "Alice", "expected name Alice, got %s", user.Name) {
		return
	}
	if !assertf(name, user.Email != nil && *user.Email == "alice@example.com", "expected email alice@example.com") {
		return
	}
	if !assertf(name, user.Status == queries.UserStatusActive, "expected status active, got %s", user.Status) {
		return
	}
	createdUserID = user.Id
	pass(name)
}

func testGetUserById(ctx context.Context, pool *pgxpool.Pool) {
	name := "GetUserById"
	user, err := queries.GetUserById(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, user.Name == "Alice", "expected name Alice, got %s", user.Name) {
		return
	}
	if !assertf(name, user.Id == createdUserID, "expected id %d, got %d", createdUserID, user.Id) {
		return
	}
	pass(name)
}
func testUpdateUserEmail(ctx context.Context, pool *pgxpool.Pool) {
	name := "UpdateUserEmail"
	email := "alice-updated@example.com"
	err := queries.UpdateUserEmail(ctx, pool, &email, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	user, err := queries.GetUserById(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, user.Email != nil && *user.Email == "alice-updated@example.com", "expected updated email") {
		return
	}
	pass(name)
}

func testCreateOrder(ctx context.Context, pool *pgxpool.Pool) {
	name := "CreateOrder"
	total := decimal.NewFromFloat(99.99)
	notes := "Test order"
	order, err := queries.CreateOrder(ctx, pool, createdUserID, total, &notes)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, order.UserId == createdUserID, "expected user_id %d, got %d", createdUserID, order.UserId) {
		return
	}
	if !assertf(name, order.Total.Equal(total), "expected total %s, got %s", total, order.Total) {
		return
	}
	pass(name)
}

func testGetOrdersByUser(ctx context.Context, pool *pgxpool.Pool) {
	name := "GetOrdersByUser"
	orders, err := queries.GetOrdersByUser(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(orders) == 1, "expected 1 order, got %d", len(orders)) {
		return
	}
	pass(name)
}

func testGetOrderTotal(ctx context.Context, pool *pgxpool.Pool) {
	name := "GetOrderTotal"
	result, err := queries.GetOrderTotal(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	expected := decimal.NewFromFloat(99.99)
	if !assertf(name, result.TotalSum != nil && result.TotalSum.Equal(expected), "expected total_sum %s", expected) {
		return
	}
	pass(name)
}

func testListActiveUsers(ctx context.Context, pool *pgxpool.Pool) {
	name := "ListActiveUsers"
	users, err := queries.ListActiveUsers(ctx, pool, queries.UserStatusActive)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(users) >= 1, "expected at least 1 active user, got %d", len(users)) {
		return
	}
	pass(name)
}
func testGetUserOrders(ctx context.Context, pool *pgxpool.Pool) {
	name := "GetUserOrders"
	results, err := queries.GetUserOrders(ctx, pool, queries.UserStatusActive)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(results) >= 1, "expected at least 1 result, got %d", len(results)) {
		return
	}
	pass(name)
}

func testCountUsersByStatus(ctx context.Context, pool *pgxpool.Pool) {
	name := "CountUsersByStatus"
	result, err := queries.CountUsersByStatus(ctx, pool, queries.UserStatusActive)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, result.UserCount >= 1, "expected count >= 1, got %d", result.UserCount) {
		return
	}
	pass(name)
}

func testSearchUsers(ctx context.Context, pool *pgxpool.Pool) {
	name := "SearchUsers"
	users, err := queries.SearchUsers(ctx, pool, "%Alice%")
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(users) >= 1, "expected at least 1 user, got %d", len(users)) {
		return
	}
	pass(name)
}

func testDeleteOrdersByUser(ctx context.Context, pool *pgxpool.Pool) {
	name := "DeleteOrdersByUser"
	count, err := queries.DeleteOrdersByUser(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, count == 1, "expected 1 deleted order, got %d", count) {
		return
	}
	pass(name)
}

// Test: GetUserProfile (board #197/#204) -- a nullable enum and a nullable
// composite column, each observed both present and as SQL NULL, plus a
// composite field containing a double quote and a comma to prove
// UserAddressFromText handles record_out's doubled-quote escaping (board
// #204) rather than truncating on it.
func testGetUserProfile(ctx context.Context, pool *pgxpool.Pool) {
	name := "GetUserProfile"

	var presentID int32
	err := pool.QueryRow(ctx,
		"INSERT INTO users (name, email, status, secondary_status, address) "+
			"VALUES ('Carol', 'carol@example.com', 'active', 'inactive', "+
			"ROW('1 Main St', 'Springfield', '12345')) RETURNING id",
	).Scan(&presentID)
	if err != nil {
		fail(name, err)
		return
	}
	var absentID int32
	err = pool.QueryRow(ctx,
		"INSERT INTO users (name, email, status, secondary_status, address) "+
			"VALUES ('Dave', 'dave@example.com', 'active', NULL, NULL) RETURNING id",
	).Scan(&absentID)
	if err != nil {
		fail(name, err)
		return
	}
	var quotedID int32
	err = pool.QueryRow(ctx,
		"INSERT INTO users (name, email, status, secondary_status, address) "+
			"VALUES ('Eve', 'eve@example.com', 'active', 'inactive', "+
			"ROW('12 \"Main\", Apt 3', 'Berlin', '10115')) RETURNING id",
	).Scan(&quotedID)
	if err != nil {
		fail(name, err)
		return
	}

	profile, err := queries.GetUserProfile(ctx, pool, presentID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, profile.SecondaryStatus != nil && *profile.SecondaryStatus == queries.UserStatusInactive, "expected secondary_status inactive, got %v", profile.SecondaryStatus) {
		return
	}
	if !assertf(name, profile.Address != nil, "expected address to be present") {
		return
	}
	if !assertf(name, profile.Address.Street != nil && *profile.Address.Street == "1 Main St", "expected address.street '1 Main St', got %v", profile.Address.Street) {
		return
	}
	if !assertf(name, profile.Address.City != nil && *profile.Address.City == "Springfield", "expected address.city 'Springfield', got %v", profile.Address.City) {
		return
	}
	if !assertf(name, profile.Address.Zip != nil && *profile.Address.Zip == "12345", "expected address.zip '12345', got %v", profile.Address.Zip) {
		return
	}

	nullProfile, err := queries.GetUserProfile(ctx, pool, absentID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, nullProfile.SecondaryStatus == nil, "expected secondary_status null, got %v", nullProfile.SecondaryStatus) {
		return
	}
	if !assertf(name, nullProfile.Address == nil, "expected address null, got %v", nullProfile.Address) {
		return
	}

	quotedProfile, err := queries.GetUserProfile(ctx, pool, quotedID)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, quotedProfile.Address != nil, "expected quoted address to be present") {
		return
	}
	if !assertf(name, quotedProfile.Address.Street != nil && *quotedProfile.Address.Street == `12 "Main", Apt 3`, "expected address.street '12 \"Main\", Apt 3', got %v", quotedProfile.Address.Street) {
		return
	}
	if !assertf(name, quotedProfile.Address.City != nil && *quotedProfile.Address.City == "Berlin", "expected address.city 'Berlin', got %v", quotedProfile.Address.City) {
		return
	}
	if !assertf(name, quotedProfile.Address.Zip != nil && *quotedProfile.Address.Zip == "10115", "expected address.zip '10115', got %v", quotedProfile.Address.Zip) {
		return
	}

	if err := queries.DeleteUser(ctx, pool, presentID); err != nil {
		fail(name, err)
		return
	}
	if err := queries.DeleteUser(ctx, pool, absentID); err != nil {
		fail(name, err)
		return
	}
	if err := queries.DeleteUser(ctx, pool, quotedID); err != nil {
		fail(name, err)
		return
	}

	pass(name)
}

func testListParams(ctx context.Context, pool *pgxpool.Pool) {
	name := "ListParams"
	statuses := []queries.UserStatus{queries.UserStatusActive, queries.UserStatusBanned}
	byStatus, err := queries.ListUserIdsByStatuses(ctx, pool, statuses)
	if err != nil {
		fail(name, err)
		return
	}
	userIds := make([]int32, 0, len(byStatus))
	for _, row := range byStatus {
		userIds = append(userIds, row.Id)
	}
	byId, err := queries.ListUserIdsByIds(ctx, pool, userIds)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(userIds) > 0 && len(byId) == len(userIds), "filter mismatch: %v vs %v", userIds, byId) {
		return
	}
	none, err := queries.ListUserIdsByIds(ctx, pool, []int32{})
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, len(none) == 0, "empty list matched %v", none) {
		return
	}
	bigints, err := queries.EncodeBigintList(ctx, pool, []int64{1, -2, 9223372036854775807})
	if err != nil {
		fail(name, err)
		return
	}
	texts, err := queries.EncodeTextList(ctx, pool, []string{`a"b`, `c\d`, "e,f", "{g}", "NULL", "", " h "})
	if err != nil {
		fail(name, err)
		return
	}
	uuids, err := queries.EncodeUuidList(ctx, pool, []uuid.UUID{
		uuid.MustParse("11111111-1111-1111-1111-111111111111"),
		uuid.MustParse("22222222-2222-2222-2222-222222222222"),
	})
	if err != nil {
		fail(name, err)
		return
	}
	encodedStatuses, err := queries.EncodeStatusList(ctx, pool, statuses)
	if err != nil {
		fail(name, err)
		return
	}
	for _, check := range []struct {
		got  *string
		want string
	}{
		{bigints.Encoded, "[1, -2, 9223372036854775807]"},
		{texts.Encoded, `["a\"b", "c\\d", "e,f", "{g}", "NULL", "", " h "]`},
		{uuids.Encoded, `["11111111-1111-1111-1111-111111111111", "22222222-2222-2222-2222-222222222222"]`},
		{encodedStatuses.Encoded, `["active", "banned"]`},
	} {
		if !assertf(name, check.got != nil && *check.got == check.want, "want %s, got %v", check.want, check.got) {
			return
		}
	}
	active, one := queries.UserStatusActive, int64(1)
	nullableStatuses, err := queries.EncodeNullableStatusList(ctx, pool, []*queries.UserStatus{&active, nil})
	if err != nil {
		fail(name, err)
		return
	}
	nullableBigints, err := queries.EncodeNullableBigintList(ctx, pool, []*int64{&one, nil})
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, nullableStatuses.Encoded != nil && *nullableStatuses.Encoded == `["active", null]` &&
		nullableBigints.Encoded != nil && *nullableBigints.Encoded == "[1, null]", "NULL elements were lost") {
		return
	}
	pass(name)
}

func testRoundTripUserAddress(ctx context.Context, pool *pgxpool.Pool) {
	name := "RoundTripUserAddress"
	street := `12 "Main", Apt \3`
	city := ""
	zip := "10115"
	address := &queries.UserAddress{Street: &street, City: &city, Zip: &zip}
	present, err := queries.RoundTripUserAddress(ctx, pool, address)
	if err != nil {
		fail(name, err)
		return
	}
	addressesMatch := present.Address != nil &&
		present.Address.Street != nil && *present.Address.Street == *address.Street &&
		present.Address.City != nil && *present.Address.City == *address.City &&
		present.Address.Zip != nil && *present.Address.Zip == *address.Zip
	if !assertf(name, addressesMatch, "expected %#v, got %#v", address, present.Address) {
		return
	}
	absent, err := queries.RoundTripUserAddress(ctx, pool, nil)
	if err != nil {
		fail(name, err)
		return
	}
	if !assertf(name, absent.Address == nil, "expected nil, got %#v", absent.Address) {
		return
	}
	pass(name)
}

func testDeleteUser(ctx context.Context, pool *pgxpool.Pool) {
	name := "DeleteUser"
	err := queries.DeleteUser(ctx, pool, createdUserID)
	if err != nil {
		fail(name, err)
		return
	}
	// Verify user is deleted
	_, err = queries.GetUserById(ctx, pool, createdUserID)
	if !assertf(name, err != nil, "expected error when fetching deleted user") {
		return
	}
	pass(name)
}

// Runs every query of sql/pg_runtime, on its own tables.
func testRuntimeChecks(ctx context.Context, pool *pgxpool.Pool) {
	_, thisFile, _, _ := runtime.Caller(0)
	schemaPath := filepath.Join(filepath.Dir(thisFile), "../sql/pg", "..", "pg_runtime", "schema.sql")
	schema, err := os.ReadFile(schemaPath)
	if err != nil {
		fail("RuntimeSchema", err)
		return
	}
	drop := "DROP TABLE IF EXISTS rt_docs; DROP TYPE IF EXISTS rt_mood; DROP TYPE IF EXISTS rt_point;"
	if _, err := pool.Exec(ctx, drop+string(schema)); err != nil {
		fail("RuntimeSchema", err)
		return
	}
	// pgx caches type information per connection, so new types need new connections.
	pool.Reset()

	check := func(name string, run func(ctx context.Context) error) {
		ctx, cancel := context.WithTimeout(ctx, 20*time.Second)
		defer cancel()
		if err := run(ctx); err != nil {
			fail(name, err)
			return
		}
		pass(name)
	}
	expect := func(got, want string) error {
		if got != want {
			return fmt.Errorf("expected %s, got %s", want, got)
		}
		return nil
	}
	total := func(ctx context.Context, name *string, score *int32, mood *queries.RtMood) (string, error) {
		row, err := queries.CountDocsNamed(ctx, pool, name, score, mood)
		return fmt.Sprint(row.Total), err
	}

	check("BatchScalar", func(ctx context.Context) error {
		if err := queries.BatchInsertDocNamesBatch(ctx, pool, []string{"a", "b"}); err != nil {
			return err
		}
		if err := queries.BatchInsertDocNamesBatch(ctx, pool, []string{}); err != nil {
			return err
		}
		extra := json.RawMessage(`{"n": 1}`)
		if err := queries.BatchInsertDocsBatch(ctx, pool, []queries.BatchInsertDocsBatchParams{
			{Name: "c", Doc: json.RawMessage(`{"c": 1}`), Extra: &extra},
			{Name: "d", Doc: json.RawMessage(`[]`)},
		}); err != nil {
			return err
		}
		if err := queries.BatchTouchDocsBatch(ctx, pool, 2); err != nil {
			return err
		}
		got, err := total(ctx, nil, nil, nil)
		if err != nil {
			return err
		}
		twice := int32(2)
		touched, err := total(ctx, nil, &twice, nil)
		if err != nil {
			return err
		}
		return expect(got+" "+touched, "4 4")
	})

	check("JsonBind", func(ctx context.Context) error {
		if _, err := queries.InsertDoc(ctx, pool, "nulls", json.RawMessage(`{}`), nil, nil, nil, nil, nil, nil, nil); err != nil {
			return err
		}
		extra := json.RawMessage(`{"e": 1}`)
		raw := json.RawMessage(`{"b":1,  "a":2}`)
		tags := []json.RawMessage{json.RawMessage(`{"t": 1}`), json.RawMessage(`2`)}
		mood := queries.RtMoodHappy
		score := int32(7)
		row, err := queries.InsertDoc(ctx, pool, "full", json.RawMessage(`{"d": 1}`), &extra, &raw, &tags, nil, &mood, &score, nil)
		if err != nil {
			return err
		}
		if row.Raw == nil {
			return fmt.Errorf("raw is NULL")
		}
		// pgx marshals a json.RawMessage, which compacts it, so only the key order survives.
		return expect(string(row.Doc)+string(*row.Raw), `{"d": 1}{"b":1,"a":2}`)
	})

	check("NullOptional", func(ctx context.Context) error {
		name := "full"
		mood := queries.RtMoodHappy
		score := int32(7)
		all, err := total(ctx, nil, nil, nil)
		if err != nil {
			return err
		}
		one, err := total(ctx, &name, &score, &mood)
		if err != nil {
			return err
		}
		return expect(all+" "+one, "6 1")
	})

	check("JsonbList", func(ctx context.Context) error {
		row, err := queries.EncodeJsonbList(ctx, pool, []json.RawMessage{json.RawMessage(`{"a": 1}`), json.RawMessage(`[2]`)})
		if err != nil {
			return err
		}
		return expect(*row.Encoded, `[{"a": 1}, [2]]`)
	})

	check("CompositeList", func(ctx context.Context) error {
		x, label := int32(1), `a "b", \c`
		point := queries.RtPoint{X: &x, Label: &label}
		row, err := queries.EncodePointList(ctx, pool, []queries.RtPoint{point, {}})
		if err != nil {
			return err
		}
		nullable, err := queries.EncodeNullablePointList(ctx, pool, []*queries.RtPoint{nil, &point})
		if err != nil {
			return err
		}
		if err := queries.SetDocSpot(ctx, pool, &point, "full"); err != nil {
			return err
		}
		if err := queries.SetDocSpot(ctx, pool, nil, "nulls"); err != nil {
			return err
		}
		ids, err := queries.ListDocIdsBySpots(ctx, pool, []queries.RtPoint{point})
		if err != nil {
			return err
		}
		return expect(fmt.Sprintf("%s %s %d", *row.Encoded, *nullable.Encoded, len(ids)),
			`[{"x": 1, "label": "a \"b\", \\c"}, {"x": null, "label": null}] [null, {"x": 1, "label": "a \"b\", \\c"}] 1`)
	})

	check("PrecastList", func(ctx context.Context) error {
		row, err := queries.EncodePrecastMoodList(ctx, pool, []string{"happy", "sad"})
		if err != nil {
			return err
		}
		return expect(*row.Encoded, `["happy", "sad"]`)
	})

	check("GroupedSelfJoin", func(ctx context.Context) error {
		parent, err := queries.InsertDoc(ctx, pool, "parent", json.RawMessage(`{}`), nil, nil, nil, nil, nil, nil, nil)
		if err != nil {
			return err
		}
		for _, name := range []string{"kid1", "kid2"} {
			if _, err := queries.InsertDoc(ctx, pool, name, json.RawMessage(`{}`), nil, nil, nil, nil, nil, nil, &parent.Id); err != nil {
				return err
			}
		}
		rows, err := queries.ListParentDocs(ctx, pool)
		if err != nil {
			return err
		}
		if len(rows) != 1 {
			return fmt.Errorf("expected 1 parent, got %d", len(rows))
		}
		return expect(fmt.Sprintf("%s %d", rows[0].Name, len(rows[0].Children)), "parent 2")
	})
}
