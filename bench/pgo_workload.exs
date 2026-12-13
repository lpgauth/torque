# PGO training workload for the torque NIF.
#
# Not a benchmark — it exercises every hot path (decode, encode, parse, get,
# and the fused compiled-pointer extraction) over representative small and
# large payloads so the Profile-Guided Optimisation build (scripts/pgo-build.sh,
# and the release CI) can collect realistic branch and call-frequency data. Run
# via that tooling with an instrumented NIF; running it directly does nothing
# useful.
#
# It deliberately has NO external dependencies (JSON is built as strings rather
# than via an encoder), so it runs in a bare mix environment — important for CI
# where pulling the full bench dep tree would be heavy and fragile.
#
# Both a small (<20 KB, normal scheduler) and a large (>20 KB, dirty CPU
# scheduler) payload are covered, since torque dispatches on input size.

# Unicode is expressed as JSON \u escapes (ASCII source) so the file stays
# parse-clean while still exercising the decoder's unescape and the encoder's
# escape paths.
small_json =
  ~s({"id":"req-0001","site":{"domain":"example.com","page":"https://example.com/articles/x","cat":["IAB1","IAB2-3"],"publisher":{"id":"pub-12345"}},"device":{"devicetype":2,"ua":"Mozilla/5.0 Macintosh; Intel Mac OS X 10_15_7 Chrome/120.0.0.0","ip":"203.0.113.42","geo":{"country":"US","lat":40.7128,"lon":-74.006,"zip":"10001"},"connectiontype":2},"user":{"id":"u-abcdef","name":"caf\\u00e9 r\\u00e9sum\\u00e9 \\u2728"},"imp":[{"id":"imp-1","banner":{"w":300,"h":250},"bidfloor":0.5},{"id":"imp-2","video":{"mimes":["video/mp4"],"maxduration":30},"bidfloor":2.0}],"regs":{"coppa":0},"ext":null,"test":true})

record = fn i ->
  ~s({"metadata":{"result_type":"recent","iso_language_code":"en"},"id":#{505_874_924_000_000_000 + i},"id_str":"#{505_874_924_000_000_000 + i}","text":"Sample tweet #{i} lorem ipsum dolor sit amet consectetur adipiscing elit","truncated":false,"in_reply_to_status_id":null,"user":{"id":#{1_000_000 + i},"screen_name":"username_#{i}","location":"San Francisco, CA","url":null,"followers_count":#{rem(i * 1337, 100_000)},"verified":false,"lang":"en","profile_image_url":"http://pbs.twimg.com/profile_images/#{i}/photo.jpeg"},"geo":null,"retweet_count":#{rem(i * 3, 1000)},"favorite_count":#{rem(i * 7, 2000)},"entities":{"hashtags":[{"text":"elixir","indices":[15,22]}],"urls":[],"user_mentions":[{"screen_name":"user_#{i}","id":#{2_000_000 + i}}]},"favorited":false,"lang":"en"})
end

# Real feeds carry much of their string data as multi-byte UTF-8, plus strings
# that need escaping (quoted HTML attributes, line breaks). Without this shape
# the encoder's UTF-8 and escape kernels go unprofiled.
unicode_record = fn i ->
  ~s({"metadata":{"result_type":"recent","iso_language_code":"ja"},"id":#{505_874_924_000_000_000 + i},"id_str":"#{505_874_924_000_000_000 + i}","text":"\\u3010\\u5b9a\\u671f\\u3011\\u65e5\\u672c\\u8a9e\\u306e\\u30c4\\u30a4\\u30fc\\u30c8 #{i} \\u3067\\u3059\\u3002\\n\\u4eca\\u65e5\\u3082\\u4e00\\u65e5\\u304a\\u75b2\\u308c\\u69d8\\u3067\\u3057\\u305f \\u2728\\ud83d\\ude0a \\"\\u5f15\\u7528\\" http:\\/\\/t.co\\/#{i}","source":"<a href=\\"http:\\/\\/twitter.com\\/download\\/iphone\\" rel=\\"nofollow\\">Twitter for iPhone<\\/a>","truncated":false,"in_reply_to_status_id":null,"user":{"id":#{1_000_000 + i},"name":"\\u3086\\u3046\\u3053 #{i}","screen_name":"yuuko_#{i}","location":"\\u6771\\u4eac\\u90fd","description":"\\u30a2\\u30cb\\u30e1\\u3068\\u30b2\\u30fc\\u30e0\\u304c\\u597d\\u304d\\u3067\\u3059\\u3002\\r\\n\\u30d5\\u30a9\\u30ed\\u30fc\\u6b53\\u8fce\\uff01\\t\\u2192 @yuuko_#{i}","url":null,"followers_count":#{rem(i * 1337, 100_000)},"verified":false,"lang":"ja"},"geo":null,"retweet_count":#{rem(i * 3, 1000)},"favorite_count":#{rem(i * 7, 2000)},"entities":{"hashtags":[{"text":"\\u65e5\\u672c","indices":[15,17]}],"urls":[],"user_mentions":[]},"favorited":false,"lang":"ja"})
end

large_json =
  ~s({"statuses":[) <>
    Enum.map_join(1..200, ",", fn i ->
      if rem(i, 2) == 0, do: record.(i), else: unicode_record.(i)
    end) <>
    ~s(],"search_metadata":{"count":200,"completed_in":0.035,"max_id":505874924095815681,"query":"%23elixir"}})

small_term = Torque.decode!(small_json)
large_term = Torque.decode!(large_json)

to_proplist = fn f, v ->
  cond do
    is_map(v) -> {Enum.map(v, fn {k, val} -> {k, f.(f, val)} end)}
    is_list(v) -> Enum.map(v, &f.(f, &1))
    true -> v
  end
end

small_proplist = to_proplist.(to_proplist, small_term)
large_proplist = to_proplist.(to_proplist, large_term)

# Elixir callers mostly encode atom-keyed maps, whose names come from the
# encoder's per-thread atom-name cache instead of the binary-key path.
to_atom_keys = fn f, v ->
  cond do
    is_map(v) -> Map.new(v, fn {k, val} -> {String.to_atom(k), f.(f, val)} end)
    is_list(v) -> Enum.map(v, &f.(f, &1))
    true -> v
  end
end

small_atoms = to_atom_keys.(to_atom_keys, small_term)
large_atoms = to_atom_keys.(to_atom_keys, large_term)

fields = ~w(/id /site/domain /site/page /site/publisher/id /site/cat
            /device/devicetype /device/ua /device/ip /device/geo/country
            /device/geo/lat /device/connectiontype /user/id /imp /regs/coppa)

# Array indexes use a distinct extraction-plan path not reached by `fields`.
indexed_fields = ~w(/imp/0/id /imp/0/banner/w /site/cat/0 /id)

# Compiled-pointer handles are built once at startup in real use, so compile
# them outside the loop and exercise only the per-request extraction below.
compiled = Torque.compile_pointers(fields)
compiled_uk = Torque.compile_pointers(fields, unique_keys: true)
compiled_idx = Torque.compile_pointers(indexed_fields)
# Train structural skipping as well as fully validated extraction.
compiled_fast = Torque.compile_pointers(fields, unique_keys: true, validate: false)

# A selected container with no deeper pointer is built through the term
# builder during the walk; train that on the large document's containers too.
large_fields = ~w(/statuses /statuses/1/user /search_metadata /statuses/2/text)
compiled_large = Torque.compile_pointers(large_fields)
compiled_root = Torque.compile_pointers([""])

# The shape of a bidder's extraction stage: one wide plan of OpenRTB fields
# read from every bid request, with the impression fields repeated for the
# first five impressions, so most of its paths are missing from any one
# request. Requests arrive compact, in each exchange's own member order, and
# carry many members the plan skips. The narrow plans above leave this shape
# unprofiled: next to them the plan walk scans wider key lists, skips more
# scalars, and stores a few dozen results a call.
ua =
  ~S|"ua":"Mozilla/5.0 (Linux; Android 14; SM-S918B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36"|

schain =
  ~S|"schain":{"ver":"1.0","complete":1,"nodes":[{"asi":"exchange.example","sid":"1234","rid":"7c3e0f6a-5d1b-4a52-9b0e-0c2f4d8e6a11","hp":1},{"asi":"reseller.example","sid":"pub-99","hp":1}]}|

blocked =
  ~S|"bcat":["IAB23","IAB24","IAB25","IAB26","IAB7-39","IAB8-5","IAB8-18","IAB9-9","IAB14-1"],"badv":["blocked-one.example","blocked-two.example","blocked-three.example","blocked-four.example","blocked-five.example","blocked-six.example"]|

eids =
  ~S|"eids":[{"source":"id-one.example","uids":[{"id":"ID1*aXf3Zk9sQ2mVb7Lr0TnYc5WdHg8Ju4Ep","atype":1,"ext":{"rtiPartner":"IDONE"}}]},{"source":"id-two.example","uids":[{"id":"e4b1c2d3-9f8a-4b7c-8d6e-5f4a3b2c1d0e","atype":3}]},{"source":"id-three.example","uids":[{"id":"AQAAAH5k2mVb7Lr0TnYc5WdHg8Ju4EpXf3Zk9sQ"}]}]|

deals =
  ~S|"pmp":{"private_auction":0,"deals":[{"id":"deal-48213","bidfloor":4.25,"bidfloorcur":"USD","at":1,"wseat":["seat-17"],"ext":{"media_types":[1]}},{"id":"deal-50977","bidfloor":6.0,"bidfloorcur":"USD","at":3,"wseat":["seat-17"]}]}|

video =
  ~S|"video":{"mimes":["video/mp4","video/webm","application/javascript"],"linearity":1,"minduration":5,"maxduration":30,"protocols":[2,3,5,6,7,8],"w":1920,"h":1080,"startdelay":0,"skip":0,"sequence":1,"minbitrate":800,"maxbitrate":12000,"playbackmethod":[1],"delivery":[2],"api":[2,7],"placement":1,"plcmt":1}|

# A web banner request, with deals, identity links and block lists.
site_banner =
  ~S|{"id":"3f0c6c1e-8a7b-4f2d-9c1a-6b5e4d3c2b1a","imp":[{"id":"1","banner":{"w":300,"h":250,"id":"1","battr":[1,2,3,5,8,9,10,14,17],"pos":1,"format":[{"w":300,"h":250},{"w":336,"h":280}]},"displaymanager":"prebid","displaymanagerver":"8.52.0","instl":0,"tagid":"div-gpt-ad-1700000000000-0","bidfloor":0.42,"bidfloorcur":"USD","secure":1,| <>
    deals <>
    ~S|,"ext":{"gpid":"/1234567/news/article/atf","estimated_clear_price":1.87,"predicted_view_rate":0.612}}],"site":{"id":"98231","domain":"news.example","cat":["IAB12","IAB12-2"],"page":"https://news.example/world/2026/07/02/markets-close-higher-after-rate-decision?utm_source=newsletter","ref":"https://www.search.example/","publisher":{"id":"4410","ext":{"publisher_code":"news-example-web"}}},"device":{| <>
    ua <>
    ~S|,"geo":{"lat":41.8781,"lon":-87.6298,"country":"USA","region":"IL","metro":"602","city":"Chicago","zip":"60601","type":2,"utcoffset":-300},"dnt":0,"lmt":0,"ip":"198.51.100.24","devicetype":4,"make":"Samsung","model":"SM-S918B","os":"Android","osv":"14","h":2340,"w":1080,"pxratio":3.0,"language":"en","carrier":"Example Mobile","connectiontype":6,"ext":{"user_agent_data":{"browsers":[{"brand":"Chromium","version":["126","0","0","0"]},{"brand":"Not.A/Brand","version":["24"]}],"platform":{"brand":"Android","version":["14"]},"mobile":1}}},"user":{"id":"7702341985512340087","buyeruid":"b-AQEAZ3k2mVb7Lr0TnYc5WdHg8Ju4EpXf","ext":{"consent":"CPc7TgAPc7TgAAGABCENC5CgAP_AAH_AAAYgHQpB7D7FbSFCyP55aLsAMAhXRkCAQqQCAASBAmABQAAQIAQCkkAYFESgBAACAAAgICJBIQAMCAgACUAAQAAAAAEAAAAAAAAIIAAAgAEAAAAIAAACAIAAEAAIAAAAEAAAmAgAAIIACAAAhAAAAAAAAAAAAAAAAgAAAAAAAAAAAAAAAAAAQOhQD2F2K2kKFkPCmQWYAQBCijIEAhUAEAAECBIAAAAAAhAIIAQAEAIAAAIACAAAgIAAAAAAAAEAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEAAAAAAAQAAAAA",| <>
    eids <>
    ~S|}},"at":1,"tmax":350,"wseat":["seat-17"],"cur":["USD"],| <>
    blocked <>
    ~S|,"regs":{"coppa":0,"gpp":"DBABMA~CPc7TgAPc7TgAAGABCENC5CgAP_AAH_AAAYg~1YNN","gpp_sid":[2,6],"ext":{"gdpr":1,"us_privacy":"1YNN","dsa":{"dsarequired":1,"pubrender":0,"datatopub":0}}},"source":{"fd":1,"tid":"0d9a2c64-6f1e-4c3b-a2d7-91e0b5c4f3a2","ext":{| <>
    schain <> ~S|}},"ext":{"seller_id":280,"private_auction":{}}}|

# An in-stream web video request: members in another order, the request id
# last, a desktop device and no user identity.
site_video =
  ~S|{"imp":[{"id":"imp-0","tagid":"player-main","bidfloor":7.5,"secure":1,| <>
    video <>
    ~S|,"metric":[{"type":"viewability","value":0.81,"vendor":"measure.example"},{"type":"player_size","value":0.6,"vendor":"EXCHANGE"}],"ext":{"wopv":"1.3"}}],"site":{"id":"55012","domain":"video.example","cat":["IAB1"],"page":"https://video.example/watch/the-long-way-home-episode-4","publisher":{"id":"88120"},"content":{"id":"ep-00412","genre":"drama","url":"https://video.example/watch/the-long-way-home-episode-4","cat":["IAB1","IAB1-5","IAB1-7"],"prodq":1,"contentrating":"TV-14","livestream":0,"len":2640,"language":"en","ext":{"channel":"Example One","network":"Example Networks"},"channel":{"name":"Example One"},"network":{"name":"Example Networks"}}},"device":{"ua":"Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Safari/605.1.15","ip":"203.0.113.77","ipv6":"2001:db8:85a3::8a2e:370:7334","geo":{"lat":47.6062,"lon":-122.3321,"country":"USA","region":"WA","metro":"819","city":"Seattle","zip":"98101","type":2,"ipservice":3,"utcoffset":-420},"language":"en","make":"Apple","model":"Macintosh","os":"macOS","osv":"10.15.7","connectiontype":2,"devicetype":2,"ext":{}},"regs":{"us_privacy":"1YNN","gpp":"DBABMA~1YNN","gpp_sid":[6],"ext":{"us_privacy":"1YNN","gpp":"DBABMA~1YNN","gpp_sid":[6]}},"user":{"ext":{}},"at":1,"tmax":250,| <>
    blocked <>
    ~S|,"source":{"pchain":"3a1f:88120","ext":{"omidpn":"Exchange","omidpv":"1.4.12",| <>
    schain <>
    ~S|,"sourcetype":1}},"test":0,"ext":{},"id":"b7e2d914-0c35-4f6e-a8d1-2e9f7c6b5a40"}|

# A connected-TV app request: app content, an advertising id and no cookie.
app_video =
  ~S|{"id":"e1a94c70-52bd-4e8f-b3c6-7d0a1f2e3b4c","at":1,"tmax":400,"cur":["USD"],"imp":[{"id":"1",| <>
    video <>
    ~S|,"instl":1,"bidfloor":18.0,"bidfloorcur":"USD","secure":1,| <>
    deals <>
    ~S|,"ext":{"predicted_video_completion_rate":0.93,"tag_id":30418822}}],"app":{"id":"601244","name":"Example TV","bundle":"com.example.tv","storeurl":"https://channelstore.example/details/601244/example-tv","cat":["IAB1","IAB1-6"],"publisher":{"id":"7731","name":"Example Media"},"content":{"genre":"comedy","title":"The Late Show With Nobody","cat":["IAB1-6"],"prodq":1,"contentrating":"TV-PG","context":1,"livestream":1,"producer":{},"len":1800,"language":"en","ext":{"channel":"Example Comedy","network":"Example Media"},"channel":{"name":"Example Comedy"},"network":{"name":"Example Media"}}},"device":{"ua":"Roku/DVP-12.5 (12.5.0.4178-C2)","ip":"192.0.2.146","geo":{"lat":33.749,"lon":-84.388,"country":"USA","region":"GA","metro":"524","city":"Atlanta","zip":"30303","type":2,"utcoffset":-240},"didsha1":"7c211433f02071597741e6ff5a8ea34789abbf43","make":"Roku","model":"3940X","os":"Roku OS","osv":"12.5","h":1080,"w":1920,"connectiontype":2,"devicetype":3,"ifa":"6f9619ff-8b86-d011-b42d-00c04fc964ff","lmt":0,"ext":{"ifa_type":"rida"}},"user":{"id":"4410982377610221","ext":{| <>
    eids <>
    ~S|}},"regs":{"coppa":0,"ext":{"us_privacy":"1YNN"}},"source":{"fd":0,"ext":{| <>
    schain <> ~S|}},"ext":{"seller_id":912}}|

# A mobile app request with three impressions, one of them audio.
app_multi =
  ~S|{"id":"0a6d3b52-4c1e-4d7a-8f90-1b2c3d4e5f60","imp":[{"id":"1","banner":{"w":320,"h":50,"pos":7,"format":[{"w":320,"h":50}],"api":[3,5,6,7]},"displaymanager":"example-sdk","displaymanagerver":"5.3.1","instl":0,"tagid":"banner-bottom","bidfloor":0.15,"bidfloorcur":"USD","secure":1},{"id":"2","banner":{"w":300,"h":250,"pos":1,"format":[{"w":300,"h":250}],"api":[3,5,6,7]},"instl":0,"tagid":"mrec-feed","bidfloor":0.6,"bidfloorcur":"USD","secure":1,"pmp":{"private_auction":1,"deals":[{"id":"deal-7001","bidfloor":1.1,"bidfloorcur":"USD","at":1}]}},{"id":"3","audio":{"mimes":["audio/mp4","audio/mpeg"],"minduration":15,"maxduration":60,"protocols":[2,3,5,6],"startdelay":0,"minbitrate":64,"maxbitrate":320,"api":[7]},"tagid":"audio-midroll","bidfloor":3.0,"bidfloorcur":"USD","secure":1}],"app":{"id":"230118","name":"Example Radio","bundle":"com.example.radio","storeurl":"https://play.example/store/apps/details?id=com.example.radio","ver":"8.14.2","cat":["IAB1-6"],"publisher":{"id":"5120"},"content":{"language":"es","livestream":1,"prodq":2}},"device":{| <>
    ua <>
    ~S|,"geo":{"lat":25.7617,"lon":-80.1918,"country":"USA","region":"FL","metro":"528","city":"Miami","zip":"33101","type":1,"utcoffset":-240},"lmt":1,"ip":"198.51.100.201","devicetype":4,"make":"Samsung","model":"SM-S918B","os":"Android","osv":"14","h":2340,"w":1080,"ppi":500,"language":"es","carrier":"Example Wireless","connectiontype":3,"ifa":"00000000-0000-0000-0000-000000000000","ext":{"ifa_type":"aaid"}},"user":{"id":"usr-55120-881273","buyeruid":"b-ZZk2mVb7Lr0TnYc5WdHg8Ju4EpXf3AQE"},"test":0,"at":2,"tmax":300,"wseat":["seat-17","seat-42"],"cur":["USD"],"regs":{"coppa":0,"gdpr":0,"us_privacy":"1YYN"},"source":{"fd":1},"ext":{"seller_id":77}}|

bid_requests = [site_banner, site_video, app_video, app_multi]

# Unvalidated extraction reports no syntax error in a region it skips.
Enum.each(bid_requests, &Torque.decode!/1)

impression_fields =
  ~w(id bidfloor bidfloorcur banner/w banner/h banner/pos banner/format video/mimes
     video/minduration video/maxduration video/protocols video/placement video/minbitrate
     video/maxbitrate audio/mimes audio/minduration audio/maxduration audio/protocols
     audio/minbitrate audio/maxbitrate pmp/private_auction pmp/deals)

request_fields =
  ~w(/id /test /regs/coppa /regs/gdpr /regs/us_privacy /regs/gpp /regs/gpp_sid /regs/ext/gdpr
     /regs/ext/us_privacy /regs/ext/gpp /regs/ext/gpp_sid /device/ua /device/ip /device/ipv6
     /device/ifa /device/lmt /device/dnt /device/os /device/devicetype /device/language
     /device/carrier /device/connectiontype /device/ext/ifa_type /device/geo/country
     /device/geo/region /device/geo/city /device/geo/zip /device/geo/lat /device/geo/lon
     /device/geo/type /site/domain /site/page /site/ref /site/cat /site/publisher/id
     /site/content/language /app/bundle /app/name /app/cat /app/publisher/id /app/content/genre
     /app/content/title /app/content/language /app/content/contentrating /user/id
     /user/buyeruid /ext/seller_id) ++
    for(i <- 0..4, field <- impression_fields, do: "/imp/#{i}/#{field}") ++
    Enum.flat_map(0..4, fn i ->
      ["/user/ext/eids/#{i}/source", "/user/ext/eids/#{i}/uids/0/id"]
    end)

compiled_requests = Torque.compile_pointers(request_fields, unique_keys: true, validate: false)
compiled_requests_checked = Torque.compile_pointers(request_fields)

IO.puts(
  "PGO workload: small=#{byte_size(small_json)}B large=#{byte_size(large_json)}B " <>
    "requests=#{Enum.map_join(bid_requests, "/", &byte_size/1)}B paths=#{length(request_fields)}"
)

decode = fn ->
  Torque.decode!(small_json)
  Torque.decode!(large_json)
end

encode = fn ->
  Torque.encode!(small_term)
  Torque.encode!(large_term)
  Torque.encode_to_iodata(small_term)
  Torque.encode_to_iodata(large_term)
  Torque.encode!(small_proplist)
  Torque.encode!(large_proplist)
  Torque.encode!(small_atoms)
  Torque.encode!(large_atoms)
end

parse_get = fn ->
  {:ok, doc} = Torque.parse(small_json)
  {:ok, doc_uk} = Torque.parse(small_json, unique_keys: true)
  Enum.each(fields, &Torque.get(doc, &1))
  Torque.get_many(doc, fields)
  Torque.get_many_nil(doc, fields)
  Torque.get_many(doc_uk, fields)
end

compiled_get = fn ->
  # Fused parse+extract on both schedulers (small = normal, large = dirty CPU).
  {:ok, _} = Torque.parse_get_many_nil(small_json, compiled)
  {:ok, _} = Torque.parse_get_many_nil(large_json, compiled)
  {:ok, _} = Torque.parse_get_many_nil(small_json, compiled_uk)
  # Array-index and unchecked paths.
  {:ok, _} = Torque.parse_get_many_nil(small_json, compiled_idx)
  {:ok, _} = Torque.parse_get_many_nil(small_json, compiled_fast)
  {:ok, _} = Torque.parse_get_many_nil(large_json, compiled_fast)
  # Compiled-pointer extraction against an already-parsed handle.
  {:ok, doc} = Torque.parse(small_json)
  Torque.get_many_nil(doc, compiled)
end

large_extract = fn ->
  {:ok, _} = Torque.parse_get_many_nil(large_json, compiled_large)
  {:ok, _} = Torque.parse_get_many_nil(large_json, compiled_root)
end

Enum.each(1..5_000, fn _ -> decode.() end)
# `floats: :decimals` unprofiled cost the small payload 28% over native floats
# instead of 13%. Light on the large one, for the reason given below.
Enum.each(1..2_000, fn _ -> Torque.decode!(small_json, floats: :decimals) end)
Enum.each(1..100, fn _ -> Torque.decode!(large_json, floats: :decimals) end)
Enum.each(1..5_000, fn _ -> encode.() end)
Enum.each(1..10_000, fn _ -> parse_get.() end)
Enum.each(1..10_000, fn _ -> compiled_get.() end)

Enum.each(1..20_000, fn _ ->
  Enum.each(bid_requests, fn json ->
    {:ok, _} = Torque.parse_get_many_nil(json, compiled_requests)
  end)
end)

Enum.each(1..2_000, fn _ ->
  Enum.each(bid_requests, fn json ->
    {:ok, _} = Torque.parse_get_many_nil(json, compiled_requests_checked)
  end)
end)

# Kept light: weighted much heavier, a large-document pass pushes the encoder
# out of the profile's hot set and changes its codegen.
Enum.each(1..500, fn _ -> large_extract.() end)

IO.puts("PGO workload complete")
