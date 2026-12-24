alias Scythe.Queries

# Splits a SQL script into statements on top-level ';' only -- unlike a naive
# `String.split(sql, ";")`, this tracks single- and double-quoted spans,
# PostgreSQL bare `$$ ... $$` dollar-quoted bodies (the tagged `$tag$ ... $tag$`
# form is not detected -- this is a script, not a module, so the splitter has
# to be a single-pass Enum.reduce without lookahead, and none of the fixture
# schemas use a tagged delimiter), and '--' line comments (an apostrophe in a
# comment must not open a phantom string -- board #224 follow-up) so a ';'
# inside a string literal, a function body, or a comment does not split the
# statement in half. '/* ... */' block comments are not handled -- no schema
# under integration_tests/sql/ uses them today.
split_sql_statements = fn sql ->
  {statements, current, _mode, _prev} =
    sql
    |> String.graphemes()
    |> Enum.reduce({[], "", :normal, ""}, fn ch, {stmts, cur, mode, prev} ->
      new_cur = cur <> ch

      case mode do
        :line_comment ->
          {stmts, new_cur, (if ch == "\n", do: :normal, else: :line_comment), ch}

        :dollar ->
          if prev == "$" and ch == "$" do
            {stmts, new_cur, :normal, ch}
          else
            {stmts, new_cur, :dollar, ch}
          end

        :single ->
          {stmts, new_cur, (if ch == "'", do: :normal, else: :single), ch}

        :double ->
          {stmts, new_cur, (if ch == "\"", do: :normal, else: :double), ch}

        :normal ->
          cond do
            ch == "'" -> {stmts, new_cur, :single, ch}
            ch == "\"" -> {stmts, new_cur, :double, ch}
            ch == "$" and prev == "$" -> {stmts, new_cur, :dollar, ch}
            ch == "-" and prev == "-" -> {stmts, new_cur, :line_comment, ch}
            ch == ";" -> {[cur | stmts], "", :normal, ch}
            true -> {stmts, new_cur, :normal, ch}
          end
      end
    end)

  [current | statements]
  |> Enum.reverse()
  |> Enum.map(&String.trim/1)
  |> Enum.filter(&(&1 != ""))
end

database_url =
  System.get_env("DATABASE_URL", "postgres://scythe:scythe@localhost:5432/scythe_test")

uri = URI.parse(database_url)
[username, password] = String.split(uri.userinfo, ":")
database = String.trim_leading(uri.path, "/")
defmodule Scythe.IntegrationRepo do
  use Ecto.Repo, otp_app: :scythe_integration_test, adapter: Ecto.Adapters.Postgres
end

{:ok, _pid} =
  Scythe.IntegrationRepo.start_link(
    hostname: uri.host,
    port: uri.port || 5432,
    username: username,
    password: password,
    database: database
  )

conn = Scythe.IntegrationRepo

# Clean slate

Ecto.Adapters.SQL.query!(conn, "DROP TABLE IF EXISTS user_tags CASCADE", [])
Ecto.Adapters.SQL.query!(conn, "DROP TABLE IF EXISTS tags CASCADE", [])
Ecto.Adapters.SQL.query!(conn, "DROP TABLE IF EXISTS orders CASCADE", [])
Ecto.Adapters.SQL.query!(conn, "DROP TABLE IF EXISTS users CASCADE", [])
Ecto.Adapters.SQL.query!(conn, "DROP TYPE IF EXISTS user_status CASCADE", [])
Ecto.Adapters.SQL.query!(conn, "DROP TYPE IF EXISTS user_address CASCADE", [])

schema_sql = File.read!(Path.join([__DIR__, "..", "..", "sql", "pg", "schema.sql"]))
schema_sql
|> split_sql_statements.()
|> Enum.each(fn stmt -> Ecto.Adapters.SQL.query!(conn, stmt, []) end)

exit_code = 0

assert = fn condition, test_name, detail ->
  unless condition do
    IO.puts(:stderr, "FAIL: #{test_name}: #{detail}")
    Process.put(:exit_code, 1)
    Process.put(:failed_tests, MapSet.put(Process.get(:failed_tests, MapSet.new()), test_name))
  end
end

pass = fn test_name, label ->
  unless MapSet.member?(Process.get(:failed_tests, MapSet.new()), test_name) do
    IO.puts("PASS: #{label}")
  end
end

Process.put(:exit_code, 0)
Process.put(:failed_tests, MapSet.new())

# Test: CreateUser
{:ok, user} = Queries.create_user(conn, "Alice", "alice@example.com", "active")
assert.(user.name == "Alice", "CreateUser", "expected name Alice, got #{user.name}")
assert.(user.email == "alice@example.com", "CreateUser", "expected email alice@example.com")
assert.(user.status == "active", "CreateUser", "expected status active, got #{user.status}")
user_id = user.id
pass.("CreateUser", "CreateUser")

# Test: GetUserById
{:ok, fetched} = Queries.get_user_by_id(conn, user_id)
assert.(fetched.id == user_id, "GetUserById", "expected id #{user_id}")
assert.(fetched.name == "Alice", "GetUserById", "expected name Alice")
assert.(fetched.email == "alice@example.com", "GetUserById", "expected email alice@example.com")
pass.("GetUserById", "GetUserById")

# Test: ListActiveUsers
{:ok, active_users} = Queries.list_active_users(conn, "active")
assert.(length(active_users) > 0, "ListActiveUsers", "should have at least one user")
first = List.first(active_users)
assert.(first.name == "Alice", "ListActiveUsers", "first user should be Alice")
pass.("ListActiveUsers", "ListActiveUsers")

# Test: CreateOrder
{:ok, order} = Queries.create_order(conn, user_id, Decimal.new("99.95"), "first order")
assert.(order.user_id == user_id, "CreateOrder", "expected user_id #{user_id}")
assert.(Decimal.equal?(order.total, Decimal.new("99.95")), "CreateOrder", "expected total 99.95, got #{order.total}")
assert.(order.notes == "first order", "CreateOrder", "expected notes 'first order'")
pass.("CreateOrder", "CreateOrder")

# Test: GetOrdersByUser
{:ok, orders} = Queries.get_orders_by_user(conn, user_id)
assert.(length(orders) == 1, "GetOrdersByUser", "expected 1 order, got #{length(orders)}")
first_order = List.first(orders)
assert.(Decimal.equal?(first_order.total, Decimal.new("99.95")), "GetOrdersByUser", "expected total 99.95")
pass.("GetOrdersByUser", "GetOrdersByUser")
# Test: GetUserProfile (board #197/#204) -- a nullable enum and a nullable
# composite column, each observed both present and as SQL NULL, plus a
# composite field containing a double quote and a comma. Postgrex decodes
# a composite into a native positional tuple, not text, so this exercises
# UserAddress.from_tuple rather than a text parser -- it still catches a
# regression that stopped decoding the composite at all (board #204).
present_sql =
  "INSERT INTO users (name, email, status, secondary_status, address) " <>
    "VALUES ('Carol', 'carol@example.com', 'active', 'inactive', " <>
    "ROW('1 Main St', 'Springfield', '12345')) RETURNING id"
{:ok, %{rows: [[present_id]]}} = Ecto.Adapters.SQL.query(conn, present_sql, [])

absent_sql =
  "INSERT INTO users (name, email, status, secondary_status, address) " <>
    "VALUES ('Dave', 'dave@example.com', 'active', NULL, NULL) RETURNING id"
{:ok, %{rows: [[absent_id]]}} = Ecto.Adapters.SQL.query(conn, absent_sql, [])

quoted_sql =
  "INSERT INTO users (name, email, status, secondary_status, address) " <>
    "VALUES ('Eve', 'eve@example.com', 'active', 'inactive', " <>
    "ROW('12 \"Main\", Apt 3', 'Berlin', '10115')) RETURNING id"
{:ok, %{rows: [[quoted_id]]}} = Ecto.Adapters.SQL.query(conn, quoted_sql, [])

{:ok, profile} = Queries.get_user_profile(conn, present_id)
assert.(profile.secondary_status == "inactive", "GetUserProfile", "expected secondary_status inactive, got #{profile.secondary_status}")
assert.(profile.address != nil, "GetUserProfile", "expected address to be present")
assert.(profile.address.street == "1 Main St", "GetUserProfile", "expected address.street '1 Main St', got #{profile.address.street}")
assert.(profile.address.city == "Springfield", "GetUserProfile", "expected address.city 'Springfield', got #{profile.address.city}")
assert.(profile.address.zip == "12345", "GetUserProfile", "expected address.zip '12345', got #{profile.address.zip}")

{:ok, null_profile} = Queries.get_user_profile(conn, absent_id)
assert.(null_profile.secondary_status == nil, "GetUserProfile", "expected secondary_status nil, got #{inspect(null_profile.secondary_status)}")
assert.(null_profile.address == nil, "GetUserProfile", "expected address nil, got #{inspect(null_profile.address)}")

{:ok, quoted_profile} = Queries.get_user_profile(conn, quoted_id)
assert.(quoted_profile.address != nil, "GetUserProfile", "expected quoted address to be present")
assert.(quoted_profile.address.street == "12 \"Main\", Apt 3", "GetUserProfile", "expected address.street '12 \"Main\", Apt 3', got #{quoted_profile.address.street}")
assert.(quoted_profile.address.city == "Berlin", "GetUserProfile", "expected address.city 'Berlin', got #{quoted_profile.address.city}")
assert.(quoted_profile.address.zip == "10115", "GetUserProfile", "expected address.zip '10115', got #{quoted_profile.address.zip}")

:ok = Queries.delete_user(conn, present_id)
:ok = Queries.delete_user(conn, absent_id)
:ok = Queries.delete_user(conn, quoted_id)
pass.("GetUserProfile", "GetUserProfile")

address = %UserAddress{street: ~S(12 "Main", Apt \3), city: "", zip: "10115"}
{:ok, round_tripped_address} = Queries.round_trip_user_address(conn, address)
assert.(round_tripped_address.address == address, "RoundTripUserAddress", "escaped composite did not round-trip")
{:ok, round_tripped_null} = Queries.round_trip_user_address(conn, nil)
assert.(round_tripped_null.address == nil, "RoundTripUserAddress", "whole-composite NULL did not round-trip")
pass.("RoundTripUserAddress", "RoundTripUserAddress")

{:ok, by_status} = Queries.list_user_ids_by_statuses(conn, ["active", "banned"])
user_ids = Enum.map(by_status, & &1.id)
{:ok, by_id} = Queries.list_user_ids_by_ids(conn, user_ids)
assert.(user_ids != [] and Enum.map(by_id, & &1.id) == user_ids, "ListParams", "int[]/enum[] filter mismatch")
{:ok, none} = Queries.list_user_ids_by_ids(conn, [])
assert.(none == [], "ListParams", "empty list matched rows")
{:ok, bigints} = Queries.encode_bigint_list(conn, [1, -2, 9_223_372_036_854_775_807])
assert.(bigints.encoded == "[1, -2, 9223372036854775807]", "ListParams", "bigint[]: #{bigints.encoded}")
{:ok, texts} = Queries.encode_text_list(conn, [~S(a"b), ~S(c\d), "e,f", "{g}", "NULL", "", " h ", nil])
assert.(texts.encoded == ~S(["a\"b", "c\\d", "e,f", "{g}", "NULL", "", " h ", null]), "ListParams", "text[]: #{texts.encoded}")
{:ok, uuids} = Queries.encode_uuid_list(conn, [<<0x11111111111111111111111111111111::128>>, <<0x22222222222222222222222222222222::128>>])
assert.(uuids.encoded == ~S(["11111111-1111-1111-1111-111111111111", "22222222-2222-2222-2222-222222222222"]), "ListParams", "uuid[]: #{uuids.encoded}")
{:ok, statuses} = Queries.encode_status_list(conn, ["active", "banned"])
assert.(statuses.encoded == ~S(["active", "banned"]), "ListParams", "enum[]: #{statuses.encoded}")
{:ok, nullable_statuses} = Queries.encode_nullable_status_list(conn, ["active", nil])
{:ok, nullable_bigints} = Queries.encode_nullable_bigint_list(conn, [1, nil])
nullables = nullable_statuses.encoded <> nullable_bigints.encoded
assert.(nullables == ~S(["active", null][1, null]), "ListParams", "NULL elements: #{nullables}")
pass.("ListParams", "ListParams")

# Test: DeleteUser (delete orders first due to FK)
{:ok, deleted_orders} = Queries.delete_orders_by_user(conn, user_id)
assert.(deleted_orders == 1, "DeleteUser", "expected 1 deleted order, got #{deleted_orders}")
:ok = Queries.delete_user(conn, user_id)
result = Queries.get_user_by_id(conn, user_id)
assert.(result == {:error, :not_found}, "DeleteUser", "user should not exist after deletion")
pass.("DeleteUser", "DeleteUser")

final_exit_code = Process.get(:exit_code, 0)

if final_exit_code == 0 do
  IO.puts("ALL TESTS PASSED")
end

System.halt(final_exit_code)
