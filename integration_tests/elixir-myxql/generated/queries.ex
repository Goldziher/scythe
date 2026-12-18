# scythe:provenance v=0.22.2 backend=elixir-myxql engine=mysql schema=sch3:4332a9c33cb39297 queries=q1:f928696deb211f90 options=opt1:cbf29ce484222325
defmodule UsersStatus do
  @moduledoc "Enum type for users_status."

  @type t :: String.t()

  @spec active() :: String.t()
  def active(), do: "active"
  @spec inactive() :: String.t()
  def inactive(), do: "inactive"
  @spec banned() :: String.t()
  def banned(), do: "banned"
  @spec values() :: [String.t()]
  def values, do: ["active", "inactive", "banned"]
end

defmodule GetLastInsertOrderRow do
  @moduledoc "Row type for GetLastInsertOrder queries."

  @type t :: %__MODULE__{
    id: integer(),
    user_id: integer(),
    total: Decimal.t(),
    notes: String.t() | nil,
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :user_id, :total, :notes, :created_at]
end

defmodule GetOrdersByUserRow do
  @moduledoc "Row type for GetOrdersByUser queries."

  @type t :: %__MODULE__{
    id: integer(),
    total: Decimal.t(),
    notes: String.t() | nil,
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :total, :notes, :created_at]
end

defmodule GetOrderTotalRow do
  @moduledoc "Row type for GetOrderTotal queries."

  @type t :: %__MODULE__{
    total_sum: Decimal.t() | nil
  }
  defstruct [:total_sum]
end

defmodule GetUserByIdRow do
  @moduledoc "Row type for GetUserById queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil,
    status: UsersStatus.t(),
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :name, :email, :status, :created_at]
end

defmodule ListActiveUsersRow do
  @moduledoc "Row type for ListActiveUsers queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil
  }
  defstruct [:id, :name, :email]
end

defmodule GetLastInsertUserRow do
  @moduledoc "Row type for GetLastInsertUser queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil,
    status: UsersStatus.t(),
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :name, :email, :status, :created_at]
end

defmodule SearchUsersRow do
  @moduledoc "Row type for SearchUsers queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil
  }
  defstruct [:id, :name, :email]
end

defmodule Scythe.Queries do

@spec create_order(MyXQL.conn(), integer(), Decimal.t(), String.t() | nil) :: :ok | {:error, term()}
def create_order(conn, user_id, total, notes) do
  case MyXQL.query(conn, "INSERT INTO orders (user_id, total, notes) VALUES (?, ?, ?)", [user_id, total, notes]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec get_last_insert_order(MyXQL.conn()) :: {:ok, %GetLastInsertOrderRow{}} | {:error, :not_found} | {:error, term()}
def get_last_insert_order(conn) do
  case MyXQL.query(conn, "SELECT id, user_id, total, notes, created_at FROM orders WHERE id = LAST_INSERT_ID()", []) do
    {:ok, %MyXQL.Result{rows: [row]}} ->
      [id, user_id, total, notes, created_at] = row
      {:ok, %GetLastInsertOrderRow{id: id, user_id: user_id, total: total, notes: notes, created_at: created_at}}
    {:ok, %MyXQL.Result{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_orders_by_user(MyXQL.conn(), integer()) :: {:ok, [%GetOrdersByUserRow{}]} | {:error, term()}
def get_orders_by_user(conn, user_id) do
  case MyXQL.query(conn, "SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC", [user_id]) do
    {:ok, %MyXQL.Result{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, total, notes, created_at] = row
        %GetOrdersByUserRow{id: id, total: total, notes: notes, created_at: created_at}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec get_order_total(MyXQL.conn(), integer()) :: {:ok, %GetOrderTotalRow{}} | {:error, :not_found} | {:error, term()}
def get_order_total(conn, user_id) do
  case MyXQL.query(conn, "SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?", [user_id]) do
    {:ok, %MyXQL.Result{rows: [row]}} ->
      [total_sum] = row
      {:ok, %GetOrderTotalRow{total_sum: total_sum}}
    {:ok, %MyXQL.Result{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec delete_orders_by_user(MyXQL.conn(), integer()) :: {:ok, non_neg_integer()} | {:error, term()}
def delete_orders_by_user(conn, user_id) do
  case MyXQL.query(conn, "DELETE FROM orders WHERE user_id = ?", [user_id]) do
    {:ok, %MyXQL.Result{num_rows: n}} -> {:ok, n}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_by_id(MyXQL.conn(), integer()) :: {:ok, %GetUserByIdRow{}} | {:error, :not_found} | {:error, term()}
def get_user_by_id(conn, id) do
  case MyXQL.query(conn, "SELECT id, name, email, status, created_at FROM users WHERE id = ?", [id]) do
    {:ok, %MyXQL.Result{rows: [row]}} ->
      [id, name, email, status, created_at] = row
      {:ok, %GetUserByIdRow{id: id, name: name, email: email, status: status, created_at: created_at}}
    {:ok, %MyXQL.Result{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec list_active_users(MyXQL.conn(), String.t()) :: {:ok, [%ListActiveUsersRow{}]} | {:error, term()}
def list_active_users(conn, status) do
  case MyXQL.query(conn, "SELECT id, name, email FROM users WHERE status = ?", [status]) do
    {:ok, %MyXQL.Result{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %ListActiveUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec create_user(MyXQL.conn(), String.t(), String.t() | nil, String.t()) :: :ok | {:error, term()}
def create_user(conn, name, email, status) do
  case MyXQL.query(conn, "INSERT INTO users (name, email, status) VALUES (?, ?, ?)", [name, email, status]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec get_last_insert_user(MyXQL.conn()) :: {:ok, %GetLastInsertUserRow{}} | {:error, :not_found} | {:error, term()}
def get_last_insert_user(conn) do
  case MyXQL.query(conn, "SELECT id, name, email, status, created_at FROM users WHERE id = LAST_INSERT_ID()", []) do
    {:ok, %MyXQL.Result{rows: [row]}} ->
      [id, name, email, status, created_at] = row
      {:ok, %GetLastInsertUserRow{id: id, name: name, email: email, status: status, created_at: created_at}}
    {:ok, %MyXQL.Result{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec update_user_email(MyXQL.conn(), String.t() | nil, integer()) :: :ok | {:error, term()}
def update_user_email(conn, email, id) do
  case MyXQL.query(conn, "UPDATE users SET email = ? WHERE id = ?", [email, id]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec delete_user(MyXQL.conn(), integer()) :: :ok | {:error, term()}
def delete_user(conn, id) do
  case MyXQL.query(conn, "DELETE FROM users WHERE id = ?", [id]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec search_users(MyXQL.conn(), String.t()) :: {:ok, [%SearchUsersRow{}]} | {:error, term()}
def search_users(conn, name) do
  case MyXQL.query(conn, "SELECT id, name, email FROM users WHERE name LIKE ?", [name]) do
    {:ok, %MyXQL.Result{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %SearchUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

end
