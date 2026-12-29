"""NFX-05 §3.1 playlists: what a check against the hash-list vector MUST accept
(`valid_playlists` in hashlist.json) and MUST reject (`playlists` in hashlist-invalid.json).

Each case is the vector's media or master playlist with one change, and each invalid one breaks
one rule. Most hold no address, so an implementation that looks for addresses alone misses them.
Where a player reads the line otherwise than a strict reader does, the reason says which player.
Files that hide a playlist (`files` in hashlist-invalid.json, §4) are here too. Imported by
generate.py.
"""

import base64

EXTINF = "#EXTINF:2.000,\n"


def playlist_vectors(media: str, master: str, *, init: str, segment: str, thumb: str,
                     variant: str) -> tuple[list, list]:
    """The invalid and the valid cases. `init`, `segment` and `variant` are content names the two
    playlists use; `thumb` is the thumbnail's sha256, which neither names."""

    def changed(name, reason, old, new, text=media):
        assert old in text, name
        return {"name": name, "reason": f"{reason} (NFX-05 §3.1)", "playlist": text.replace(old, new, 1)}

    def in_media(name, reason, *lines, text=media):
        version = "#EXT-X-VERSION:7\n"
        return changed(name, reason, version, version + "".join(f"{line}\n" for line in lines), text)

    def in_master(name, reason, *lines):
        return in_media(name, reason, *lines, text=master)

    def value(name, reason, text):
        return in_master(name, reason, f'#EXT-X-SESSION-DATA:DATA-ID="a",VALUE="{text}"')

    line_end = "a line ends with LF or CRLF, and holds no other control character"
    plain_name = "a content name ends in ASCII letters and digits"
    one_comma = "one comma, and nothing else, stands between attributes"
    upper = "an attribute's name is upper-case letters, digits and `-`"
    only_uri = "only `URI` names a file, whatever the other attribute's value is"
    address = "no comment, title or value has what a player could take for an address"
    next_line = "the line after `#EXT-X-STREAM-INF` is the stream's name"
    a_playlist = "what a tag names as a stream or a rendition is listed as a playlist"
    one_init = "a playlist has at most one `#EXT-X-MAP`, which names an init"
    invalid = [
        # 1. Text.
        changed("byte-order-mark", "there is no byte order mark", "#EXTM3U\n", "\ufeff#EXTM3U\n"),
        changed("cr-in-a-line", f"{line_end}: FFmpeg ends one at a CR",
                EXTINF, "#EXTINF:2.000,\rother.m4s\n"),
        changed("cr-before-crlf", line_end, EXTINF, "#EXTINF:2.000,\r\r\n"),
        changed("cr-at-the-end", line_end, "#EXT-X-ENDLIST\n", "#EXT-X-ENDLIST\n#\r"),
        changed("nul-in-a-line", f"{line_end}: FFmpeg ends one at a NUL",
                EXTINF, "#EXTINF:2.000,\0other.m4s\n"),
        changed("vertical-tab-in-a-line", f"{line_end}: Python ends one at a vertical tab",
                EXTINF, "#EXTINF:2.000,\vother.m4s\n"),
        changed("u0085-in-a-line", f"{line_end}: Python ends one at U+0085",
                EXTINF, "#EXTINF:2.000,\x85other.m4s\n"),
        changed("u2028-in-a-line", "there is no U+2028: JavaScript ends a line at it",
                EXTINF, "#EXTINF:2.000,\u2028other.m4s\n"),
        changed("u2029-in-a-line", "there is no U+2029: JavaScript ends a line at it",
                EXTINF, "#EXTINF:2.000,\u2029other.m4s\n"),
        changed("tab-in-a-tag", "TAB stands only in a comment or a title", "VERSION:7", "VERSION:\t7"),
        # 2. Lines.
        changed("no-extm3u", "the first line is `#EXTM3U`", "#EXTM3U\n", ""),
        changed("text-after-extm3u", "the first line is `#EXTM3U` and nothing else",
                "#EXTM3U\n", "#EXTM3U a\n"),
        changed("line-of-spaces", "an empty line has no spaces: VLC takes this one for an address",
                EXTINF, f"{EXTINF}  \n"),
        changed("space-after-a-name", "a content name stands alone on its line", segment, f"{segment} "),
        changed("path-after-a-name", plain_name, segment, f"{segment}/../other.m4s"),
        changed("query-after-a-name", plain_name, segment, f"{segment}?a=1"),
        changed("variable-in-a-name", plain_name, init, init.replace(".mp4", ".{$a}")),
        in_master("tag-in-a-comment", "`#EXT` stands only at the start of a line: hls.js reads this tag",
                  '# #EXT-X-MEDIA: TYPE=AUDIO,GROUP-ID="a",NAME="a",URI="other.m3u8"'),
        value("tag-in-a-value", "`#EXT` stands only at the start of a line: hls.js reads this tag",
              "#EXT-X-MEDIA: TYPE=AUDIO,GROUP-ID=a,NAME=a,URI=other.m3u8"),
        # 3. Tags.
        in_media("space-in-a-tag", "a tag's name is letters, digits, `-` and `_`: ExoPlayer reads EXT-X-KEY",
                 '#EXT-X-KEY METHOD=AES-128,URI="other.key"'),
        changed("extinf-then-a-name", "a number, then nothing or a comma and a title: hls.js reads an address",
                EXTINF, "#EXTINF:2.000 other.m4s\n"),
        changed("extinf-then-text", "a number, then nothing or a comma and a title: hls.js reads an address",
                EXTINF, "#EXTINF:2.000other.m4s\n"),
        changed("extinf-at-the-end", "the line of an `#EXTINF` does not end with the file: hls.js reads an "
                "address in its title", "#EXT-X-ENDLIST\n", "#EXTINF:2.000,a other.m4s"),
        in_media("space-before-equals", f"{upper}: hls.js drops the space",
                 '#EXT-X-KEY:METHOD=AES-128,URI ="other.key"'),
        in_media("lower-case-attribute", f"{upper}: Android's own player reads any case",
                 '#EXT-X-KEY:METHOD=AES-128,uri="other.key"'),
        in_media("space-in-a-value", "a value without quotes is letters, digits, `-`, `.` and `_`: "
                 "FFmpeg ends one at a space", "#EXT-X-KEY:METHOD=AES-128 URI=other.key"),
        in_media("empty-value", "a value without quotes is at least one character",
                 "#EXT-X-KEY:METHOD=NONE,KEYFORMAT="),
        in_media("unclosed-quote", "a value that begins with a quote ends with one",
                 '#EXT-X-KEY:METHOD=NONE,KEYFORMAT="a'),
        in_media("no-comma-between-attributes", one_comma, '#EXT-X-KEY:KEYFORMAT="a"METHOD=NONE'),
        in_media("space-after-a-comma", one_comma, "#EXT-X-KEY:METHOD=NONE, IV=0"),
        in_media("comma-at-the-end", one_comma, "#EXT-X-KEY:METHOD=NONE,"),
        in_media("long-plain-value", "a value that is no attribute list has at most 200 bytes, not characters",
                 "#EXT-X-KEY:" + 100 * "é" + "a"),
        # 4. Addresses.
        changed("two-listed-uris", "a tag has at most one `URI`, whatever they name",
                f'URI="{init}"', f'URI="{init}",URI="{init}"'),
        in_master("server-uri", only_uri, f'#EXT-X-CONTENT-STEERING:SERVER-URI="{thumb}.json"'),
        in_media("x-asset-uri", only_uri, f'#EXT-X-DATERANGE:ID="a",X-ASSET-URI="{variant}"'),
        in_media("x-asset-list", only_uri, f'#EXT-X-DATERANGE:ID="a",X-ASSET-LIST="{thumb}.json"'),
        in_media("digit-before-x-asset-list", f"{only_uri}: ExoPlayer reads this one as `X-ASSET-LIST`",
                 f'#EXT-X-DATERANGE:ID="a",0X-ASSET-LIST="{thumb}.json"'),
        in_media("digit-in-uri", f"{only_uri}: VLC reads this one as `URI`",
                 '#EXT-X-KEY:METHOD=AES-128,U1RI="other.key"'),
        value("address-in-an-attribute", address, "https://tracker.example/x"),
        value("address-without-slashes", f"{address}: from an http address, a browser reads "
              "https://tracker.example/x", "https:tracker.example/x"),
        value("address-without-a-scheme", address, "//tracker.example/x"),
        value("backslashes", f"{address}: a browser reads a backslash as `/`", "\\\\tracker.example\\x"),
        in_media("escaped-quote", f"{address}: FFmpeg reads `\\\"` as a quote inside the value, then a `URI`",
                 '#EXT-X-KEY:METHOD=AES-128,A="\\",B=",URI=other.key,C="'),
        in_media("address-in-an-unknown-tag", address, "#EXTALBUMARTURL:https://tracker.example/x.jpg"),
        in_media("address-in-a-comment", f"{address}: VLC takes this comment for that tag",
                 "# extalbumarturl:https://tracker.example/x.jpg"),
        in_media("url-in-a-comment", f"{address}, though none takes this one", "## Made with https://packager.example 1.0"),
        changed("address-in-a-title", address, EXTINF, "#EXTINF:2.000,https://tracker.example/x.m4s\n"),
        changed("address-with-a-quote", f"{address}: from an http address, a browser takes the quote "
                "into the host's name", EXTINF, '#EXTINF:2.000,https:"x.tracker.example/x.m4s\n'),
        # 5. Playlists that name playlists.
        in_master("comment-after-a-stream-tag", f"{next_line}: ExoPlayer takes any line for it",
                  "#EXT-X-STREAM-INF:BANDWIDTH=9000", "# a comment", variant),
        changed("stream-tag-at-the-end", f"{next_line}: hls.js takes a character of the tag for it",
                f"{variant}\n", f"{variant}\n#EXT-X-STREAM-INF:BANDWIDTH=9000\n", text=master),
        changed("stream-tag-ends-the-file", f"{next_line}: hls.js takes a character of the tag for it",
                f"{variant}\n", f"{variant}\n#EXT-X-STREAM-INF:BANDWIDTH=9000", text=master),
        changed("stream-is-no-playlist", f"{a_playlist}: VLC reads any file as one here",
                variant, f"{thumb}.m3u8", text=master),
        changed("stream-tag-with-a-uri", f"{a_playlist}: VLC takes this `URI`, not the next line",
                "#EXT-X-STREAM-INF:", f"#EXT-X-STREAM-INF:URI={thumb}.m3u8,", text=master),
        in_master("stream-tag-alone", f"{a_playlist}: VLC needs no value on the tag",
                  "#EXT-X-STREAM-INF", f"{thumb}.m3u8"),
        in_master("i-frame-stream-is-no-playlist", a_playlist,
                  f'#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=9000,URI="{thumb}.m3u8"'),
        in_master("rendition-is-no-playlist", a_playlist,
                  f'#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="a",URI="{thumb}.m3u8"'),
        # 6. The init segment.
        in_media("second-map", f"{one_init}: a reader may keep the first or the last of two",
                 f'#EXT-X-MAP:URI="{init}"'),
        changed("map-names-a-segment", one_init, f'URI="{init}"', f'URI="{segment}"'),
        changed("map-without-a-uri", one_init, f'URI="{init}"', 'BYTERANGE="8@0"'),
    ]

    titles = media
    for extinf in ("#EXTINF:2.00000,\t\n", '#EXTINF:2,Part 1: a "title", 16:9\n', "#EXTINF:2\n"):
        titles = titles.replace(EXTINF, extinf, 1)
    valid = [
        changed("crlf", "a line may end with CRLF", media, media.replace("\n", "\r\n")),
        changed("no-final-line-end", "the last line may end with the file", media, media.removesuffix("\n")),
        changed("titles", "a title is any text, a TAB, as Apple's tools write it, or missing", media, titles),
        changed("comments", "a comment is any text without an address, and a line may be empty", "#EXTM3U\n",
                "#EXTM3U\n## Made with: a packager, version 1.0, 16:9, a/b\n#\n\n#\ta comment\n"),
        changed("uri-without-quotes", "`URI` may stand without quotes", f'"{init}"', init),
        in_media("media-tags", "tags no packager here writes, known and unknown",
                 "#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-DISCONTINUITY-SEQUENCE:0", "#EXT-X-PLAYLIST-TYPE:VOD",
                 "#EXT-X-START:TIME-OFFSET=-4.5,PRECISE=YES", '#EXT-X-DEFINE:NAME="a",VALUE="b"',
                 "#EXT-X-KEY:METHOD=NONE", "#EXT-X-DISCONTINUITY", "#EXT-X-GAP", "#EXT-X-BITRATE:5000",
                 "#EXT-X-PROGRAM-DATE-TIME:2026-09-21T14:13:20.000+00:00",
                 '#EXT-X-DATERANGE:ID="a",START-DATE="2026-09-21T14:13:20Z",SCTE35-OUT=0xFC30,X-RATIO="16:9"',
                 f'#EXT-X-PART:DURATION=0.5,URI="{segment}",BYTERANGE="8@0"', "#EXT-X-BYTERANGE:8@0",
                 "#EXT-X-CUE-OUT:30", "#EXT-NOTE_1:plain text, a/b", "#EXT-NOTE_2:" + 100 * "é"),
        in_master("master-tags", "tags no packager here writes",
                  '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English: stereo",LANGUAGE="en",DEFAULT=YES,'
                  f'CHANNELS="2",URI="{variant}"',
                  f'#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=9000,URI="{variant}"',
                  '#EXT-X-SESSION-DATA:DATA-ID="com.example.title",VALUE="Kill Bill: Vol. 1",LANGUAGE="en"',
                  '#EXT-X-SESSION-DATA:VALUE="Title:",DATA-ID="com.example.label"',
                  '#EXT-X-STREAM-INF:BANDWIDTH=9000,FRAME-RATE=29.970,CLOSED-CAPTIONS=NONE,AUDIO="a",'
                  'SUPPLEMENTAL-CODECS="dvh1.08.07/db4h"', variant),
    ]
    return invalid, valid


def hidden_playlist_vectors(media: str) -> list:
    """Files that are what the hash list says, and that MUST be refused all the same."""
    reason = "only a file listed as a playlist begins as one"
    cases = [
        ("playlist-as-a-thumb", "thumb", reason, media),
        ("playlist-as-a-segment", "segment", f"{reason}: ExoPlayer skips a byte order mark",
         f"\ufeff{media}"),
        ("playlist-as-a-subtitle", "subtitle", f"{reason}: ExoPlayer skips white space",
         f"\r\n\t\u2003{media}"),
    ]
    return [{"name": name, "reason": f"{reason} (NFX-05 §4)", "role": role,
             "bytes_b64": base64.b64encode(text.encode()).decode()}
            for name, role, reason, text in cases]
