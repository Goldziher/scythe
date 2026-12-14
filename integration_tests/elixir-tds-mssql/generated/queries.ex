# scythe:provenance v=0.21.1 backend=elixir-tds engine=mssql schema=sch3:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325
defmodule CreateOrderRow do
  @moduledoc "Row type for CreateOrder queries."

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
    active: boolean(),
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :name, :email, :active, :created_at]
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

defmodule CreateUserRow do
  @moduledoc "Row type for CreateUser queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil,
    active: boolean(),
    created_at: NaiveDateTime.t()
  }
  defstruct [:id, :name, :email, :active, :created_at]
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

@spec create_order(pid(), integer(), integer(), Decimal.t(), String.t() | nil) :: {:ok, %CreateOrderRow{}} | {:error, :not_found} | {:error, term()}
def create_order(conn, id, user_id, total, notes) do
  case Tds.query(conn, "INSERT INTO orders (id, user_id, total, notes)
OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at
VALUES (@1, @2, @3, @4)", [%Tds.Parameter{name: "@1", value: id, type: :integer}, %Tds.Parameter{name: "@2", value: user_id, type: :integer}, %Tds.Parameter{name: "@3", value: total, type: :decimal}, %Tds.Parameter{name: "@4", value: notes, type: :string}]) do
    {:ok, %{rows: [row | _]}} ->
      [id, user_id, total, notes, created_at] = row
      {:ok, %CreateOrderRow{id: id, user_id: user_id, total: total, notes: notes, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_orders_by_user(pid(), integer()) :: {:ok, [%GetOrdersByUserRow{}]} | {:error, term()}
def get_orders_by_user(conn, user_id) do
  case Tds.query(conn, "SELECT id, total, notes, created_at FROM orders WHERE user_id = @1 ORDER BY created_at DESC", [%Tds.Parameter{name: "@1", value: user_id, type: :integer}]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, total, notes, created_at] = row
        %GetOrdersByUserRow{id: id, total: total, notes: notes, created_at: created_at}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec get_order_total(pid(), integer()) :: {:ok, %GetOrderTotalRow{}} | {:error, :not_found} | {:error, term()}
def get_order_total(conn, user_id) do
  case Tds.query(conn, "SELECT SUM(total) AS total_sum FROM orders WHERE user_id = @1", [%Tds.Parameter{name: "@1", value: user_id, type: :integer}]) do
    {:ok, %{rows: [row | _]}} ->
      [total_sum] = row
      {:ok, %GetOrderTotalRow{total_sum: total_sum}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec delete_orders_by_user(pid(), integer()) :: {:ok, non_neg_integer()} | {:error, term()}
def delete_orders_by_user(conn, user_id) do
  case Tds.query(conn, "DELETE FROM orders WHERE user_id = @1", [%Tds.Parameter{name: "@1", value: user_id, type: :integer}]) do
    {:ok, %{num_rows: n}} -> {:ok, n}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_by_id(pid(), integer()) :: {:ok, %GetUserByIdRow{}} | {:error, :not_found} | {:error, term()}
def get_user_by_id(conn, id) do
  case Tds.query(conn, "SELECT id, name, email, active, created_at FROM users WHERE id = @1", [%Tds.Parameter{name: "@1", value: id, type: :integer}]) do
    {:ok, %{rows: [row | _]}} ->
      [id, name, email, active, created_at] = row
      {:ok, %GetUserByIdRow{id: id, name: name, email: email, active: active, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec list_active_users(pid()) :: {:ok, [%ListActiveUsersRow{}]} | {:error, term()}
def list_active_users(conn) do
  case Tds.query(conn, "SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)", []) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %ListActiveUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec create_user(pid(), integer(), String.t(), String.t() | nil, boolean()) :: {:ok, %CreateUserRow{}} | {:error, :not_found} | {:error, term()}
def create_user(conn, id, name, email, active) do
  case Tds.query(conn, "INSERT INTO users (id, name, email, active)
OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at
VALUES (@1, @2, @3, @4)", [%Tds.Parameter{name: "@1", value: id, type: :integer}, %Tds.Parameter{name: "@2", value: name, type: :string}, %Tds.Parameter{name: "@3", value: email, type: :string}, %Tds.Parameter{name: "@4", value: (if is_nil(active), do: nil, else: (if active, do: 1, else: 0)), type: :boolean}]) do
    {:ok, %{rows: [row | _]}} ->
      [id, name, email, active, created_at] = row
      {:ok, %CreateUserRow{id: id, name: name, email: email, active: active, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec update_user_email(pid(), String.t() | nil, integer()) :: :ok | {:error, term()}
def update_user_email(conn, email, id) do
  case Tds.query(conn, "UPDATE users SET email = @1 WHERE id = @2", [%Tds.Parameter{name: "@1", value: email, type: :string}, %Tds.Parameter{name: "@2", value: id, type: :integer}]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec delete_user(pid(), integer()) :: :ok | {:error, term()}
def delete_user(conn, id) do
  case Tds.query(conn, "DELETE FROM users WHERE id = @1", [%Tds.Parameter{name: "@1", value: id, type: :integer}]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec search_users(pid(), String.t()) :: {:ok, [%SearchUsersRow{}]} | {:error, term()}
def search_users(conn, name) do
  case Tds.query(conn, "SELECT id, name, email FROM users WHERE name LIKE @1", [%Tds.Parameter{name: "@1", value: name, type: :string}]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %SearchUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

end
