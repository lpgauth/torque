# Benchmark: Torque vs glazer, jiffy, Jason, OTP JSON
#
# Run with: MIX_ENV=bench mix run bench/torque_bench.exs
# CI JSON output: BENCH_OUTPUT=json MIX_ENV=bench mix run bench/torque_bench.exs
#
# glazer is benchmarked with UTF-8 validation enabled — `validate_utf8` on
# decode, `force_utf8` on encode (both default OFF in glazer, needs >= 0.5.15)
# — so every library in the comparison provides the guarantee Torque always
# does: JSON strings are valid UTF-8. Keep these options in sync with
# bench/glazer_pgo_workload.exs so glazer's PGO profile matches the
# benchmarked configuration.

# CI formatter for github-action-benchmark (customBiggerIsBetter)
if System.get_env("BENCH_OUTPUT") == "json" do
  defmodule CIFormatter do
    @behaviour Benchee.Formatter

    @impl true
    def format(suite, _opts) do
      group = Agent.get(:bench_group, & &1)

      Enum.map(suite.scenarios, fn scenario ->
        %{
          "name" => scenario.name,
          "group" => group,
          "unit" => "iterations/s",
          "value" => scenario.run_time_data.statistics.ips
        }
      end)
    end

    @impl true
    def write(entries, _opts) do
      Agent.update(:bench_results, &(&1 ++ entries))
    end
  end

  Agent.start_link(fn -> [] end, name: :bench_results)
  Agent.start_link(fn -> "" end, name: :bench_group)
end

ci_formatters =
  if System.get_env("BENCH_OUTPUT") == "json",
    do: [{CIFormatter, []}],
    else: []

defmodule BenchGroup do
  def set(group) do
    if System.get_env("BENCH_OUTPUT") == "json" do
      Agent.update(:bench_group, fn _ -> group end)
    end
  end
end

# Sample JSON payload (~1.2KB)
sample_json =
  Jason.encode!(%{
    "id" => "req-#{:rand.uniform(1_000_000)}",
    "site" => %{
      "domain" => "example.com",
      "page" => "https://example.com/articles/some-article-title",
      "ref" => "https://google.com/search?q=something",
      "publisher" => %{"id" => "pub-12345"},
      "cat" => ["IAB1", "IAB2-3"]
    },
    "device" => %{
      "devicetype" => 2,
      "ua" =>
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
      "ip" => "203.0.113.42",
      "ipv6" => "2001:db8::1",
      "ifa" => "cdda802e-fb9c-47ad-0794d394fbbd",
      "os" => "Apple iOS",
      "geo" => %{
        "country" => "US",
        "lat" => 40.7128,
        "lon" => -74.006,
        "region" => "NY",
        "type" => 2,
        "zip" => "10001"
      },
      "connectiontype" => 2,
      "carrier" => "Verizon",
      "language" => "en"
    },
    "user" => %{
      "id" => "user-abcdef123456",
      "buyeruid" => "buyer-xyz789",
      "ext" => %{
        "eids" => [
          %{"source" => "adserver.org", "uids" => [%{"id" => "uid-tdid-1234"}]},
          %{"source" => "criteo.com", "uids" => [%{"id" => "uid-criteo-5678"}]},
          %{"source" => "uidapi.com", "uids" => [%{"id" => "uid2-raw-token-abcdef"}]}
        ]
      }
    },
    "imp" => [
      %{
        "id" => "imp-1",
        "banner" => %{"w" => 300, "h" => 250, "pos" => 1},
        "bidfloor" => 0.5,
        "pmp" => %{
          "private_auction" => 1,
          "deals" => [
            %{"id" => "deal-abc", "bidfloor" => 1.0},
            %{"id" => "deal-def", "bidfloor" => 0.75}
          ]
        }
      },
      %{
        "id" => "imp-2",
        "video" => %{
          "mimes" => ["video/mp4", "video/webm"],
          "minduration" => 5,
          "maxduration" => 30,
          "protocols" => [2, 5],
          "placement" => 1
        },
        "bidfloor" => 2.0
      }
    ],
    "regs" => %{"coppa" => 0},
    "ext" => %{"appnexus" => %{"seller_member_id" => 1410}}
  })

IO.puts("JSON payload size: #{byte_size(sample_json)} bytes\n")

fields = [
  "/id",
  "/site/domain",
  "/device/ip",
  "/device/geo/country",
  "/user/id"
]

# Bid response for encoding benchmark
bid_response = %{
  id: "req-123",
  cur: "USD",
  seatbid: [
    %{
      seat: "458",
      bid: [
        %{
          id: "bid-abc",
          impid: "imp-1",
          price: 1.5,
          adomain: ["advertiser.com"],
          adm: "<script src=\"https://tracker.example.com/imp?id=123\"></script>",
          cid: "campaign-1",
          crid: "creative-1",
          burl: "https://tracker.example.com/win?id=123&price=${AUCTION_PRICE}",
          iurl: "https://cdn.example.com/preview.jpg"
        }
      ]
    }
  ],
  ext: %{protocol: "5.3"}
}

# jiffy proplist format (same data)
bid_response_proplist =
  {[
     {:id, "req-123"},
     {:cur, "USD"},
     {:seatbid,
      [
        {[
           {:seat, "458"},
           {:bid,
            [
              {[
                 {:id, "bid-abc"},
                 {:impid, "imp-1"},
                 {:price, 1.5},
                 {:adomain, ["advertiser.com"]},
                 {:adm, "<script src=\"https://tracker.example.com/imp?id=123\"></script>"},
                 {:cid, "campaign-1"},
                 {:crid, "creative-1"},
                 {:burl, "https://tracker.example.com/win?id=123&price=${AUCTION_PRICE}"},
                 {:iurl, "https://cdn.example.com/preview.jpg"}
               ]}
            ]}
         ]}
      ]}
   ]}

# Generate a synthetic ~750 KB JSON payload resembling a Twitter API response.
# Each status entry contains a full user object, entities, and metadata (~2.4 KB/entry).
large_json =
  Jason.encode!(%{
    "statuses" =>
      Enum.map(1..320, fn i ->
        uid = rem(i, 200)

        %{
          "metadata" => %{"result_type" => "recent", "iso_language_code" => "en"},
          "created_at" => "Sun Aug 31 00:29:15 +0000 2014",
          "id" => 505_874_924_000_000_000 + i,
          "id_str" => Integer.to_string(505_874_924_000_000_000 + i),
          "text" =>
            "Sample tweet #{i} #elixir #benchmark @user_#{uid} lorem ipsum dolor sit amet " <>
              "consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore et dolore magna aliqua",
          "source" =>
            "<a href=\"http://twitter.com/download/iphone\" rel=\"nofollow\">Twitter for iPhone</a>",
          "truncated" => false,
          "in_reply_to_status_id" => nil,
          "in_reply_to_status_id_str" => nil,
          "in_reply_to_user_id" => nil,
          "in_reply_to_user_id_str" => nil,
          "in_reply_to_screen_name" => nil,
          "user" => %{
            "id" => 1_000_000 + uid,
            "id_str" => Integer.to_string(1_000_000 + uid),
            "name" => "User Name #{uid}",
            "screen_name" => "username_#{uid}",
            "location" => "San Francisco, CA",
            "description" =>
              "Software engineer and open source contributor. Building things at the intersection of technology and creativity.",
            "url" => nil,
            "entities" => %{"description" => %{"urls" => []}},
            "protected" => false,
            "followers_count" => rem(i * 1337, 100_000),
            "friends_count" => rem(i * 42, 5_000),
            "listed_count" => rem(i * 7, 500),
            "created_at" => "Mon Jan 01 00:00:00 +0000 2010",
            "favourites_count" => rem(i * 13, 50_000),
            "utc_offset" => nil,
            "time_zone" => nil,
            "geo_enabled" => false,
            "verified" => false,
            "statuses_count" => rem(i * 17, 10_000),
            "lang" => "en",
            "contributors_enabled" => false,
            "is_translator" => false,
            "is_translation_enabled" => false,
            "profile_background_color" => "C0DEED",
            "profile_background_image_url" =>
              "http://pbs.twimg.com/profile_background_images/#{uid}/bg.png",
            "profile_background_image_url_https" =>
              "https://pbs.twimg.com/profile_background_images/#{uid}/bg.png",
            "profile_background_tile" => false,
            "profile_image_url" => "http://pbs.twimg.com/profile_images/#{uid}/photo_normal.jpeg",
            "profile_image_url_https" =>
              "https://pbs.twimg.com/profile_images/#{uid}/photo_normal.jpeg",
            "profile_banner_url" => "https://pbs.twimg.com/profile_banners/#{uid}/1409318784",
            "profile_link_color" => "0084B4",
            "profile_sidebar_border_color" => "C0DEED",
            "profile_sidebar_fill_color" => "DDEEF6",
            "profile_text_color" => "333333",
            "profile_use_background_image" => true,
            "default_profile" => true,
            "default_profile_image" => false,
            "following" => false,
            "follow_request_sent" => false,
            "notifications" => false
          },
          "geo" => nil,
          "coordinates" => nil,
          "place" => nil,
          "contributors" => nil,
          "retweet_count" => rem(i * 3, 1000),
          "favorite_count" => rem(i * 7, 2000),
          "entities" => %{
            "hashtags" => [
              %{"text" => "elixir", "indices" => [15, 22]},
              %{"text" => "benchmark", "indices" => [23, 33]}
            ],
            "symbols" => [],
            "urls" => [],
            "user_mentions" => [
              %{
                "screen_name" => "user_#{uid}",
                "name" => "User #{uid}",
                "id" => 2_000_000 + uid,
                "id_str" => Integer.to_string(2_000_000 + uid),
                "indices" => [34, 42]
              }
            ]
          },
          "favorited" => false,
          "retweeted" => false,
          "lang" => "en"
        }
      end),
    "search_metadata" => %{
      "count" => 320,
      "completed_in" => 0.035,
      "max_id" => 505_874_924_095_815_681,
      "since_id" => 0,
      "query" => "%23elixir",
      "refresh_url" => "?since_id=505874924095815681&q=%23elixir&include_entities=1"
    }
  })

IO.puts("Large JSON payload size: #{byte_size(large_json)} bytes\n")

large_decoded_json = Torque.decode!(large_json)

# Convert to proplist format (binary keys) for libraries that support it
to_proplist = fn f, v ->
  cond do
    is_map(v) -> {Enum.map(v, fn {k, val} -> {k, f.(f, val)} end)}
    is_list(v) -> Enum.map(v, &f.(f, &1))
    true -> v
  end
end

large_decoded_proplist = to_proplist.(to_proplist, large_decoded_json)

# Small payloads (~120 B and ~280 B)
small_payloads = [
  {"116 B event",
   Jason.encode!(%{
     "id" => "evt-8f3a2c",
     "type" => "click",
     "ts" => 1_765_584_000_123,
     "user" => %{"id" => 98231, "name" => "Ada"},
     "tags" => ["a", "b"],
     "score" => 0.87
   })},
  {"284 B OpenRTB",
   Jason.encode!(%{
     "id" => "req-5c1e9b7d",
     "imp" => [%{"id" => "1", "bidfloor" => 0.25, "banner" => %{"w" => 320, "h" => 50}}],
     "site" => %{"domain" => "example.com", "page" => "https://example.com/news/article-1"},
     "device" => %{
       "ip" => "203.0.113.7",
       "ua" => "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)",
       "geo" => %{"country" => "US"}
     },
     "tmax" => 120
   })}
]

for {label, json} <- small_payloads do
  term = Jason.decode!(json, keys: :atoms)

  BenchGroup.set("Decode — #{label}")
  IO.puts("=== DECODE BENCHMARK (#{byte_size(json)} bytes) ===\n")

  Benchee.run(
    %{
      "glazer decode" => fn -> :glazer_json.decode(json, [:validate_utf8]) end,
      "jason decode" => fn -> Jason.decode!(json) end,
      "jiffy decode" => fn -> :jiffy.decode(json, [:return_maps]) end,
      "otp json decode" => fn -> :json.decode(json) end,
      "torque decode" => fn -> Torque.decode!(json) end
    },
    warmup: 2,
    time: 5,
    memory_time: 2,
    percentiles: [50, 95, 99],
    formatters:
      [
        {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
      ] ++ ci_formatters
  )

  BenchGroup.set("Encode — #{label}")
  IO.puts("\n=== ENCODE BENCHMARK (#{byte_size(json)} bytes) ===\n")

  Benchee.run(
    %{
      "jason encode!/1 (map, atom keys)" => fn -> Jason.encode!(term) end,
      "jiffy encode/1 (map, atom keys)" => fn -> :jiffy.encode(term) end,
      "otp json json:encode/1 (map, atom keys)" => fn -> :json.encode(term) end,
      "glazer encode/2 (map, atom keys)" => fn -> :glazer_json.encode(term, [:force_utf8]) end,
      "torque encode!/1 (map, atom keys)" => fn -> Torque.encode!(term) end
    },
    warmup: 2,
    time: 5,
    memory_time: 2,
    percentiles: [50, 95, 99],
    formatters:
      [
        {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
      ] ++ ci_formatters
  )

  IO.puts("")
end

BenchGroup.set("Decode — 1.2 KB OpenRTB")
IO.puts("=== DECODE BENCHMARK ===\n")

Benchee.run(
  %{
    "glazer decode" => fn -> :glazer_json.decode(sample_json, [:validate_utf8]) end,
    "jason decode" => fn -> Jason.decode!(sample_json) end,
    "jiffy decode" => fn -> :jiffy.decode(sample_json, [:return_maps]) end,
    "otp json decode" => fn -> :json.decode(sample_json) end,
    "torque decode" => fn -> Torque.decode!(sample_json) end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

BenchGroup.set("Decode — 750 KB Twitter")
IO.puts("\n=== LARGE JSON DECODE BENCHMARK ===\n")

Benchee.run(
  %{
    "glazer decode" => fn -> :glazer_json.decode(large_json, [:validate_utf8]) end,
    "jason decode" => fn -> Jason.decode!(large_json) end,
    "jiffy decode" => fn -> :jiffy.decode(large_json, [:return_maps]) end,
    "otp json decode" => fn -> :json.decode(large_json) end,
    "torque decode" => fn -> Torque.decode!(large_json) end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

BenchGroup.set("Encode — 1.2 KB OpenRTB")
IO.puts("\n=== ENCODE BENCHMARK ===\n")

Benchee.run(
  %{
    "jason encode!/1 (map, atom keys)" => fn -> Jason.encode!(bid_response) end,
    "jason encode_to_iodata!/1 (map, atom keys)" => fn ->
      Jason.encode_to_iodata!(bid_response)
    end,
    "jiffy encode/1 (map, atom keys)" => fn -> :jiffy.encode(bid_response) end,
    "jiffy encode/2 (proplist, atom keys)" => fn ->
      :jiffy.encode(bid_response_proplist, [:force_utf8])
    end,
    "otp json json:encode/1 (map, atom keys)" => fn -> :json.encode(bid_response) end,
    "glazer encode/2 (map, atom keys)" => fn ->
      :glazer_json.encode(bid_response, [:force_utf8])
    end,
    "torque encode!/1 (map, atom keys)" => fn -> Torque.encode!(bid_response) end,
    "torque encode_to_iodata/1 (map, atom keys)" => fn ->
      Torque.encode_to_iodata(bid_response)
    end,
    "torque encode!/1 (proplist, atom keys)" => fn -> Torque.encode!(bid_response_proplist) end,
    "torque encode_to_iodata/1 (proplist, atom keys)" => fn ->
      Torque.encode_to_iodata(bid_response_proplist)
    end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

BenchGroup.set("Encode — 750 KB Twitter")
IO.puts("\n=== LARGE JSON ENCODE BENCHMARK ===\n")

Benchee.run(
  %{
    "jason encode!/1 (map, binary keys)" => fn -> Jason.encode!(large_decoded_json) end,
    "jason encode_to_iodata!/1 (map, binary keys)" => fn ->
      Jason.encode_to_iodata!(large_decoded_json)
    end,
    "jiffy encode/1 (map, binary keys)" => fn -> :jiffy.encode(large_decoded_json) end,
    "jiffy encode/1 (proplist, binary keys)" => fn -> :jiffy.encode(large_decoded_proplist) end,
    "otp json json:encode/1 (map, binary keys)" => fn -> :json.encode(large_decoded_json) end,
    "glazer encode/2 (map, binary keys)" => fn ->
      :glazer_json.encode(large_decoded_json, [:force_utf8])
    end,
    "torque encode!/1 (map, binary keys)" => fn -> Torque.encode!(large_decoded_json) end,
    "torque encode_to_iodata/1 (map, binary keys)" => fn ->
      Torque.encode_to_iodata(large_decoded_json)
    end,
    "torque encode!/1 (proplist, binary keys)" => fn -> Torque.encode!(large_decoded_proplist) end,
    "torque encode_to_iodata/1 (proplist, binary keys)" => fn ->
      Torque.encode_to_iodata(large_decoded_proplist)
    end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

# Pre-compiled jq paths for glazer (application-time constants, like torque's
# JSON pointer strings) — reused inside the timed function below.
glazer_paths =
  Enum.map(
    [".id", ".site.domain", ".device.ip", ".device.geo.country", ".user.id"],
    &:glazer.compile_path/1
  )

BenchGroup.set("Parse — 1.2 KB OpenRTB")
IO.puts("\n=== PARSE BENCHMARK ===\n")

Benchee.run(
  %{
    "torque parse" => fn -> Torque.parse(sample_json) end,
    "torque parse(unique_keys)" => fn -> Torque.parse(sample_json, unique_keys: true) end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

BenchGroup.set("Extract 5 fields — 1.2 KB OpenRTB")
IO.puts("\n=== EXTRACT 5 FIELDS BENCHMARK ===\n")

# Compiled at startup in real use, like glazer's compiled jq paths above, so the
# handles are built once here and only the per-document call is timed.
pointers = Torque.compile_pointers(fields)
pointers_uk = Torque.compile_pointers(fields, unique_keys: true)
pointers_fast = Torque.compile_pointers(fields, unique_keys: true, validate: false)

# End-to-end from raw JSON: each library does its full setup plus 5 extractions,
# so the comparison is apples-to-apples — torque parse + get vs glazer decode +
# find (it has no lazy handle, so it must fully decode first).
Benchee.run(
  %{
    "glazer decode + find x5" => fn ->
      d = :glazer_json.decode(sample_json, [:validate_utf8])
      for p <- glazer_paths, do: :glazer.find(d, p)
    end,
    "torque parse + get x5" => fn ->
      {:ok, doc} = Torque.parse(sample_json)
      for f <- fields, do: Torque.get(doc, f)
    end,
    "torque parse + get_many" => fn ->
      {:ok, doc} = Torque.parse(sample_json)
      Torque.get_many(doc, fields)
    end,
    "torque parse(unique_keys) + get_many" => fn ->
      {:ok, doc} = Torque.parse(sample_json, unique_keys: true)
      Torque.get_many(doc, fields)
    end,
    "torque parse_get_many_nil" => fn ->
      Torque.parse_get_many_nil(sample_json, pointers)
    end,
    "torque parse_get_many_nil unique_keys" => fn ->
      Torque.parse_get_many_nil(sample_json, pointers_uk)
    end,
    "torque parse_get_many_nil unique_keys validate: false" => fn ->
      Torque.parse_get_many_nil(sample_json, pointers_fast)
    end
  },
  warmup: 2,
  time: 5,
  memory_time: 2,
  percentiles: [50, 95, 99],
  formatters:
    [
      {Benchee.Formatters.Console, percentiles: [50, 95, 99]}
    ] ++ ci_formatters
)

# Write accumulated CI results to JSON
if System.get_env("BENCH_OUTPUT") == "json" do
  results = Agent.get(:bench_results, & &1)

  {sha, 0} = System.cmd("git", ["rev-parse", "--short", "HEAD"])

  comparison = %{
    "commit" => String.trim(sha),
    "date" => DateTime.utc_now() |> DateTime.to_iso8601(),
    "results" => results
  }

  File.write!("bench_comparison.json", Jason.encode!(comparison))

  torque_results =
    results
    |> Enum.filter(fn r -> String.starts_with?(r["name"], "torque") end)
    |> Enum.map(fn r ->
      [category, payload] = String.split(r["group"], " — ", parts: 2)

      variant =
        r["name"]
        |> String.replace(~r/^torque\s*/, "")
        |> String.replace(~r/[\[\]()]/, "")
        |> String.trim()

      trend_name =
        case category do
          "Encode" -> "encode #{variant} (#{payload})"
          _ -> "#{variant} (#{payload})"
        end

      %{"name" => trend_name, "unit" => r["unit"], "value" => r["value"]}
    end)

  File.write!("bench_torque.json", Jason.encode!(torque_results))

  IO.puts("\nWrote #{length(results)} comparison + #{length(torque_results)} trend results")
end
