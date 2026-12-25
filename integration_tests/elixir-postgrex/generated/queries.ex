# scythe:provenance v=0.22.2 backend=elixir-postgrex engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:9ff53cc56b9a2723 options=opt1:cbf29ce484222325
defmodule UserStatus do
  @moduledoc "Enum type for user_status."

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

defmodule UserAddress do
  @moduledoc "Composite type for user_address."

  @type t :: %__MODULE__{
    street: term(),
    city: term(),
    zip: term()
  }

  defstruct [:street, :city, :zip]

  def from_tuple(nil), do: nil

  def from_tuple({street, city, zip}) do
    %__MODULE__{
      street: street,
      city: city,
      zip: zip,
    }
  end

  def to_tuple(%__MODULE__{} = value) do
    {value.street, value.city, value.zip}
  end
end

defmodule ListUserIdsByIdsRow do
  @moduledoc "Row type for ListUserIdsByIds queries."

  @type t :: %__MODULE__{
    id: integer()
  }
  defstruct [:id]
end

defmodule ListUserIdsByStatusesRow do
  @moduledoc "Row type for ListUserIdsByStatuses queries."

  @type t :: %__MODULE__{
    id: integer()
  }
  defstruct [:id]
end

defmodule EncodeBigintListRow do
  @moduledoc "Row type for EncodeBigintList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeTextListRow do
  @moduledoc "Row type for EncodeTextList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeUuidListRow do
  @moduledoc "Row type for EncodeUuidList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeStatusListRow do
  @moduledoc "Row type for EncodeStatusList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeNullableBigintListRow do
  @moduledoc "Row type for EncodeNullableBigintList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeNullableTextListRow do
  @moduledoc "Row type for EncodeNullableTextList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule EncodeNullableStatusListRow do
  @moduledoc "Row type for EncodeNullableStatusList queries."

  @type t :: %__MODULE__{
    encoded: String.t() | nil
  }
  defstruct [:encoded]
end

defmodule CreateOrderRow do
  @moduledoc "Row type for CreateOrder queries."

  @type t :: %__MODULE__{
    id: integer(),
    user_id: integer(),
    total: Decimal.t(),
    notes: String.t() | nil,
    created_at: DateTime.t()
  }
  defstruct [:id, :user_id, :total, :notes, :created_at]
end

defmodule GetOrdersByUserRow do
  @moduledoc "Row type for GetOrdersByUser queries."

  @type t :: %__MODULE__{
    id: integer(),
    total: Decimal.t(),
    notes: String.t() | nil,
    created_at: DateTime.t()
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

defmodule GetOrderWeightTotalRow do
  @moduledoc "Row type for GetOrderWeightTotal queries."

  @type t :: %__MODULE__{
    weight_total: float() | nil
  }
  defstruct [:weight_total]
end

defmodule GetUserByIdRow do
  @moduledoc "Row type for GetUserById queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil,
    status: UserStatus.t(),
    created_at: DateTime.t()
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

defmodule CreateUserRow do
  @moduledoc "Row type for CreateUser queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    email: String.t() | nil,
    status: UserStatus.t(),
    created_at: DateTime.t()
  }
  defstruct [:id, :name, :email, :status, :created_at]
end

defmodule GetUserOrdersRow do
  @moduledoc "Row type for GetUserOrders queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    total: Decimal.t() | nil,
    notes: String.t() | nil
  }
  defstruct [:id, :name, :total, :notes]
end

defmodule CountUsersByStatusRow do
  @moduledoc "Row type for CountUsersByStatus queries."

  @type t :: %__MODULE__{
    status: UserStatus.t(),
    user_count: integer()
  }
  defstruct [:status, :user_count]
end

defmodule GetUserWithTagsRow do
  @moduledoc "Row type for GetUserWithTags queries."

  @type t :: %__MODULE__{
    id: integer(),
    name: String.t(),
    tag_name: String.t()
  }
  defstruct [:id, :name, :tag_name]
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

defmodule GetUserProfileRow do
  @moduledoc "Row type for GetUserProfile queries."

  @type t :: %__MODULE__{
    id: integer(),
    secondary_status: UserStatus | nil.t(),
    address: UserAddress | nil
  }
  defstruct [:id, :secondary_status, :address]
end

defmodule RoundTripUserAddressRow do
  @moduledoc "Row type for RoundTripUserAddress queries."

  @type t :: %__MODULE__{
    address: UserAddress | nil
  }
  defstruct [:address]
end

defmodule GetUserAsJsonRow do
  @moduledoc "Row type for GetUserAsJson queries."

  @type t :: %__MODULE__{
    payload: map() | nil
  }
  defstruct [:payload]
end

defmodule GetUsersAsJsonRow do
  @moduledoc "Row type for GetUsersAsJson queries."

  @type t :: %__MODULE__{
    payload: list(map()) | nil
  }
  defstruct [:payload]
end

defmodule GetUserOrdersAsJsonRow do
  @moduledoc "Row type for GetUserOrdersAsJson queries."

  @type t :: %__MODULE__{
    payload: list(map()) | nil
  }
  defstruct [:payload]
end

defmodule Scythe.Queries do

@spec list_user_ids_by_ids(Postgrex.conn(), list(integer())) :: {:ok, [%ListUserIdsByIdsRow{}]} | {:error, term()}
def list_user_ids_by_ids(conn, ids) do
  case Postgrex.query(conn, "SELECT id FROM users WHERE id = ANY($1) ORDER BY id", [ids]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id] = row
        %ListUserIdsByIdsRow{id: id}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec list_user_ids_by_statuses(Postgrex.conn(), list(UserStatus)) :: {:ok, [%ListUserIdsByStatusesRow{}]} | {:error, term()}
def list_user_ids_by_statuses(conn, statuses) do
  case Postgrex.query(conn, "SELECT id FROM users WHERE status = ANY($1) ORDER BY id", [statuses]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id] = row
        %ListUserIdsByStatusesRow{id: id}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec encode_bigint_list(Postgrex.conn(), list(integer())) :: {:ok, %EncodeBigintListRow{}} | {:error, :not_found} | {:error, term()}
def encode_bigint_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::bigint[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeBigintListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_text_list(Postgrex.conn(), list(String.t())) :: {:ok, %EncodeTextListRow{}} | {:error, :not_found} | {:error, term()}
def encode_text_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::text[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeTextListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_uuid_list(Postgrex.conn(), list(String.t())) :: {:ok, %EncodeUuidListRow{}} | {:error, :not_found} | {:error, term()}
def encode_uuid_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::uuid[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeUuidListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_status_list(Postgrex.conn(), list(UserStatus)) :: {:ok, %EncodeStatusListRow{}} | {:error, :not_found} | {:error, term()}
def encode_status_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::user_status[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeStatusListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_nullable_bigint_list(Postgrex.conn(), list(integer() | nil)) :: {:ok, %EncodeNullableBigintListRow{}} | {:error, :not_found} | {:error, term()}
def encode_nullable_bigint_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::bigint[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeNullableBigintListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_nullable_text_list(Postgrex.conn(), list(String.t() | nil)) :: {:ok, %EncodeNullableTextListRow{}} | {:error, :not_found} | {:error, term()}
def encode_nullable_text_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::text[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeNullableTextListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec encode_nullable_status_list(Postgrex.conn(), list(UserStatus | nil)) :: {:ok, %EncodeNullableStatusListRow{}} | {:error, :not_found} | {:error, term()}
def encode_nullable_status_list(conn, p1) do
  case Postgrex.query(conn, "SELECT to_jsonb($1::user_status[])::text AS encoded", [p1]) do
    {:ok, %{rows: [row | _]}} ->
      [encoded] = row
      {:ok, %EncodeNullableStatusListRow{encoded: encoded}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec create_order(Postgrex.conn(), integer(), Decimal.t(), String.t() | nil) :: {:ok, %CreateOrderRow{}} | {:error, :not_found} | {:error, term()}
def create_order(conn, user_id, total, notes) do
  case Postgrex.query(conn, "INSERT INTO orders (user_id, total, notes) VALUES ($1, $2, $3) RETURNING id, user_id, total, notes, created_at", [user_id, total, notes]) do
    {:ok, %{rows: [row | _]}} ->
      [id, user_id, total, notes, created_at] = row
      {:ok, %CreateOrderRow{id: id, user_id: user_id, total: total, notes: notes, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_orders_by_user(Postgrex.conn(), integer()) :: {:ok, [%GetOrdersByUserRow{}]} | {:error, term()}
def get_orders_by_user(conn, user_id) do
  case Postgrex.query(conn, "SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC", [user_id]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, total, notes, created_at] = row
        %GetOrdersByUserRow{id: id, total: total, notes: notes, created_at: created_at}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec get_order_total(Postgrex.conn(), integer()) :: {:ok, %GetOrderTotalRow{}} | {:error, :not_found} | {:error, term()}
def get_order_total(conn, user_id) do
  case Postgrex.query(conn, "SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1", [user_id]) do
    {:ok, %{rows: [row | _]}} ->
      [total_sum] = row
      {:ok, %GetOrderTotalRow{total_sum: total_sum}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_order_weight_total(Postgrex.conn(), integer()) :: {:ok, %GetOrderWeightTotalRow{}} | {:error, :not_found} | {:error, term()}
def get_order_weight_total(conn, user_id) do
  case Postgrex.query(conn, "SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = $1", [user_id]) do
    {:ok, %{rows: [row | _]}} ->
      [weight_total] = row
      {:ok, %GetOrderWeightTotalRow{weight_total: weight_total}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec delete_orders_by_user(Postgrex.conn(), integer()) :: {:ok, non_neg_integer()} | {:error, term()}
def delete_orders_by_user(conn, user_id) do
  case Postgrex.query(conn, "DELETE FROM orders WHERE user_id = $1", [user_id]) do
    {:ok, %{num_rows: n}} -> {:ok, n}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_by_id(Postgrex.conn(), integer()) :: {:ok, %GetUserByIdRow{}} | {:error, :not_found} | {:error, term()}
def get_user_by_id(conn, id) do
  case Postgrex.query(conn, "SELECT id, name, email, status, created_at FROM users WHERE id = $1", [id]) do
    {:ok, %{rows: [row | _]}} ->
      [id, name, email, status, created_at] = row
      {:ok, %GetUserByIdRow{id: id, name: name, email: email, status: status, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec list_active_users(Postgrex.conn(), String.t()) :: {:ok, [%ListActiveUsersRow{}]} | {:error, term()}
def list_active_users(conn, status) do
  case Postgrex.query(conn, "SELECT id, name, email FROM users WHERE status = $1", [status]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %ListActiveUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec create_user(Postgrex.conn(), String.t(), String.t() | nil, String.t()) :: {:ok, %CreateUserRow{}} | {:error, :not_found} | {:error, term()}
def create_user(conn, name, email, status) do
  case Postgrex.query(conn, "INSERT INTO users (name, email, status) VALUES ($1, $2, $3) RETURNING id, name, email, status, created_at", [name, email, status]) do
    {:ok, %{rows: [row | _]}} ->
      [id, name, email, status, created_at] = row
      {:ok, %CreateUserRow{id: id, name: name, email: email, status: status, created_at: created_at}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec update_user_email(Postgrex.conn(), String.t() | nil, integer()) :: :ok | {:error, term()}
def update_user_email(conn, email, id) do
  case Postgrex.query(conn, "UPDATE users SET email = $1 WHERE id = $2", [email, id]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec delete_user(Postgrex.conn(), integer()) :: :ok | {:error, term()}
def delete_user(conn, id) do
  case Postgrex.query(conn, "DELETE FROM users WHERE id = $1", [id]) do
    {:ok, _} -> :ok
    {:error, err} -> {:error, err}
  end
end

@spec get_user_orders(Postgrex.conn(), String.t()) :: {:ok, [%GetUserOrdersRow{}]} | {:error, term()}
def get_user_orders(conn, status) do
  case Postgrex.query(conn, "SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = $1", [status]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, total, notes] = row
        %GetUserOrdersRow{id: id, name: name, total: total, notes: notes}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec count_users_by_status(Postgrex.conn(), String.t()) :: {:ok, %CountUsersByStatusRow{}} | {:error, :not_found} | {:error, term()}
def count_users_by_status(conn, status) do
  case Postgrex.query(conn, "SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = $1", [status]) do
    {:ok, %{rows: [row | _]}} ->
      [status, user_count] = row
      {:ok, %CountUsersByStatusRow{status: status, user_count: user_count}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_with_tags(Postgrex.conn(), integer()) :: {:ok, [%GetUserWithTagsRow{}]} | {:error, term()}
def get_user_with_tags(conn, id) do
  case Postgrex.query(conn, "SELECT u.id, u.name, t.name AS tag_name
FROM users u
INNER JOIN user_tags ut ON u.id = ut.user_id
INNER JOIN tags t ON ut.tag_id = t.id
WHERE u.id = $1", [id]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, tag_name] = row
        %GetUserWithTagsRow{id: id, name: name, tag_name: tag_name}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec search_users(Postgrex.conn(), String.t()) :: {:ok, [%SearchUsersRow{}]} | {:error, term()}
def search_users(conn, name) do
  case Postgrex.query(conn, "SELECT id, name, email FROM users WHERE name LIKE $1", [name]) do
    {:ok, %{rows: rows}} ->
      results = Enum.map(rows, fn row ->
        [id, name, email] = row
        %SearchUsersRow{id: id, name: name, email: email}
      end)
      {:ok, results}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_profile(Postgrex.conn(), integer()) :: {:ok, %GetUserProfileRow{}} | {:error, :not_found} | {:error, term()}
def get_user_profile(conn, id) do
  case Postgrex.query(conn, "SELECT id, secondary_status, address FROM users WHERE id = $1", [id]) do
    {:ok, %{rows: [row | _]}} ->
      [id, secondary_status, address] = row
      {:ok, %GetUserProfileRow{id: id, secondary_status: secondary_status, address: UserAddress.from_tuple(address)}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec round_trip_user_address(Postgrex.conn(), UserAddress | nil) :: {:ok, %RoundTripUserAddressRow{}} | {:error, :not_found} | {:error, term()}
def round_trip_user_address(conn, address) do
  case Postgrex.query(conn, "INSERT INTO users (name, status, address)
VALUES ('Composite Parameter Round Trip', 'active', ($1::user_address))
RETURNING address", [if(is_nil(address), do: nil, else: UserAddress.to_tuple(address))]) do
    {:ok, %{rows: [row | _]}} ->
      [address] = row
      {:ok, %RoundTripUserAddressRow{address: UserAddress.from_tuple(address)}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_as_json(Postgrex.conn(), integer()) :: {:ok, %GetUserAsJsonRow{}} | {:error, :not_found} | {:error, term()}
def get_user_as_json(conn, id) do
  case Postgrex.query(conn, "SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = $1", [id]) do
    {:ok, %{rows: [row | _]}} ->
      [payload] = row
      {:ok, %GetUserAsJsonRow{payload: payload}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_users_as_json(Postgrex.conn()) :: {:ok, %GetUsersAsJsonRow{}} | {:error, :not_found} | {:error, term()}
def get_users_as_json(conn) do
  case Postgrex.query(conn, "SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u", []) do
    {:ok, %{rows: [row | _]}} ->
      [payload] = row
      {:ok, %GetUsersAsJsonRow{payload: payload}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

@spec get_user_orders_as_json(Postgrex.conn(), integer()) :: {:ok, %GetUserOrdersAsJsonRow{}} | {:error, :not_found} | {:error, term()}
def get_user_orders_as_json(conn, id) do
  case Postgrex.query(conn, "SELECT json_agg(o.* ORDER BY o.id) AS payload
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
WHERE u.id = $1
GROUP BY u.id", [id]) do
    {:ok, %{rows: [row | _]}} ->
      [payload] = row
      {:ok, %GetUserOrdersAsJsonRow{payload: payload}}
    {:ok, %{rows: []}} -> {:error, :not_found}
    {:error, err} -> {:error, err}
  end
end

end
