defmodule ScytheIntegrationTest.MixProject do
  use Mix.Project

  def project do
    [
      app: :scythe_integration_test,
      version: "0.1.0",
      elixir: "~> 1.17",
      start_permanent: false,
      elixirc_paths: ["generated"],
      deps: deps()
    ]
  end

  def application do
    [
      extra_applications: [:logger]
    ]
  end

  defp deps do
    [
      {:jamdb_oracle, "~> 0.5.12"},
      {:decimal, "~> 3.2 and >= 3.2.1"}
    ]
  end
end
