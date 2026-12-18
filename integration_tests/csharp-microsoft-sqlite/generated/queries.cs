// scythe:provenance v=0.22.2 backend=csharp-microsoft-sqlite engine=sqlite schema=sch3:588fb635332179bc queries=q1:f7199f36438b6396 options=opt1:cbf29ce484222325
#nullable enable

using System.Threading.Tasks;
using Microsoft.Data.Sqlite;

public static class Queries {

public static async Task CreateOrder(SqliteConnection conn, long user_id, double total, string? notes) {
    await using var cmd = new SqliteCommand(@"INSERT INTO orders (user_id, total, notes) VALUES (?1, ?2, ?3)", conn);
    cmd.Parameters.AddWithValue("?1", user_id);
    cmd.Parameters.AddWithValue("?2", total);
    cmd.Parameters.AddWithValue("?3", notes);
    await cmd.ExecuteNonQueryAsync();
}

public record GetOrdersByUserRow(
    long Id,
    double Total,
    string? Notes,
    string CreatedAt
);

public static async Task<List<GetOrdersByUserRow>> GetOrdersByUser(SqliteConnection conn, long user_id) {
    await using var cmd = new SqliteCommand(@"SELECT id, total, notes, created_at FROM orders WHERE user_id = ?1 ORDER BY created_at DESC", conn);
    cmd.Parameters.AddWithValue("?1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<GetOrdersByUserRow>();
    while (await reader.ReadAsync()) {
        results.Add(new GetOrdersByUserRow(
            reader.GetInt64(0),
            reader.GetDouble(1),
            reader.IsDBNull(2) ? null : reader.GetString(2),
            reader.GetString(3)
        ));
    }
    return results;
}

public record GetOrderTotalRow(
    double? TotalSum
);

public static async Task<GetOrderTotalRow> GetOrderTotal(SqliteConnection conn, long user_id) {
    await using var cmd = new SqliteCommand(@"SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?1", conn);
    cmd.Parameters.AddWithValue("?1", user_id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetOrderTotal expected exactly one row but found none");
    return new GetOrderTotalRow(
        reader.IsDBNull(0) ? null : reader.GetDouble(0)
    );
}

public static async Task<int> DeleteOrdersByUser(SqliteConnection conn, long user_id) {
    await using var cmd = new SqliteCommand(@"DELETE FROM orders WHERE user_id = ?1", conn);
    cmd.Parameters.AddWithValue("?1", user_id);
    return await cmd.ExecuteNonQueryAsync();
}

public record GetUserByIdRow(
    long Id,
    string Name,
    string? Email,
    string Status,
    string CreatedAt
);

public static async Task<GetUserByIdRow> GetUserById(SqliteConnection conn, long id) {
    await using var cmd = new SqliteCommand(@"SELECT id, name, email, status, created_at FROM users WHERE id = ?1", conn);
    cmd.Parameters.AddWithValue("?1", id);
    await using var reader = await cmd.ExecuteReaderAsync();
    if (!await reader.ReadAsync()) throw new InvalidOperationException("GetUserById expected exactly one row but found none");
    return new GetUserByIdRow(
        reader.GetInt64(0),
        reader.GetString(1),
        reader.IsDBNull(2) ? null : reader.GetString(2),
        reader.GetString(3),
        reader.GetString(4)
    );
}

public record ListActiveUsersRow(
    long Id,
    string Name,
    string? Email
);

public static async Task<List<ListActiveUsersRow>> ListActiveUsers(SqliteConnection conn, string status) {
    await using var cmd = new SqliteCommand(@"SELECT id, name, email FROM users WHERE status = ?1", conn);
    cmd.Parameters.AddWithValue("?1", status);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<ListActiveUsersRow>();
    while (await reader.ReadAsync()) {
        results.Add(new ListActiveUsersRow(
            reader.GetInt64(0),
            reader.GetString(1),
            reader.IsDBNull(2) ? null : reader.GetString(2)
        ));
    }
    return results;
}

public static async Task CreateUser(SqliteConnection conn, string name, string? email, string status) {
    await using var cmd = new SqliteCommand(@"INSERT INTO users (name, email, status) VALUES (?1, ?2, ?3)", conn);
    cmd.Parameters.AddWithValue("?1", name);
    cmd.Parameters.AddWithValue("?2", email);
    cmd.Parameters.AddWithValue("?3", status);
    await cmd.ExecuteNonQueryAsync();
}

public static async Task UpdateUserEmail(SqliteConnection conn, string? email, long id) {
    await using var cmd = new SqliteCommand(@"UPDATE users SET email = ?1 WHERE id = ?2", conn);
    cmd.Parameters.AddWithValue("?1", email);
    cmd.Parameters.AddWithValue("?2", id);
    await cmd.ExecuteNonQueryAsync();
}

public static async Task DeleteUser(SqliteConnection conn, long id) {
    await using var cmd = new SqliteCommand(@"DELETE FROM users WHERE id = ?1", conn);
    cmd.Parameters.AddWithValue("?1", id);
    await cmd.ExecuteNonQueryAsync();
}

public record SearchUsersRow(
    long Id,
    string Name,
    string? Email
);

public static async Task<List<SearchUsersRow>> SearchUsers(SqliteConnection conn, string name) {
    await using var cmd = new SqliteCommand(@"SELECT id, name, email FROM users WHERE name LIKE ?1", conn);
    cmd.Parameters.AddWithValue("?1", name);
    await using var reader = await cmd.ExecuteReaderAsync();
    var results = new List<SearchUsersRow>();
    while (await reader.ReadAsync()) {
        results.Add(new SearchUsersRow(
            reader.GetInt64(0),
            reader.GetString(1),
            reader.IsDBNull(2) ? null : reader.GetString(2)
        ));
    }
    return results;
}

}
