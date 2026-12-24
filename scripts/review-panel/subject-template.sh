# subject_object_field <file> <object> <key>
# Prints the string value of <key> inside the top-level object <object> of a
# JSON file, or nothing. The search stops at the object's own closing brace,
# found by walking the text with string state, so a key the object lacks is
# never answered from a sibling that comes later in the file, and a brace
# inside a value ("mu-[0-9]{3}") does not end the object early.
# Handles one level: a nested object inside <object> ends the search at the
# nested object's close. Values with \-escapes are returned as written.
subject_object_field() {
  tr '\n' ' ' < "$1" | awk -v obj="$2" -v key="$3" '
    {
      s = $0
      if (!match(s, "\"" obj "\"[ \t]*:[ \t]*[{]")) exit
      s = substr(s, RSTART + RLENGTH)
      body = ""; instr = 0; n = length(s)
      for (i = 1; i <= n; i++) {
        c = substr(s, i, 1)
        if (instr) {
          if (c == "\\") { body = body c substr(s, i + 1, 1); i++; continue }
          if (c == "\"") instr = 0
        } else {
          if (c == "\"") instr = 1
          else if (c == "}") break
        }
        body = body c
      }
      if (!match(body, "\"" key "\"[ \t]*:[ \t]*\"")) exit
      v = substr(body, RSTART + RLENGTH)
      out = ""; n = length(v)
      for (i = 1; i <= n; i++) {
        c = substr(v, i, 1)
        if (c == "\\") { out = out c substr(v, i + 1, 1); i++; continue }
        if (c == "\"") break
        out = out c
      }
      print out
    }'
}
