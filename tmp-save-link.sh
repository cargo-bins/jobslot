#!/bin/sh
# Saves what the linker needs, so that the VM can link it.
out=$LINK_DIR
rm -rf "$out"; mkdir -p "$out"
i=0; : > "$out/args"
while [ $# -gt 0 ]; do
  a=$1; shift
  case $a in
    -o) shift; continue;;
    -L*) [ "$a" = -L ] && shift; continue;;
    @*) echo "response file" >&2; exit 1;;
  esac
  if [ -f "$a" ]; then
    i=$((i+1)); n=$i-$(basename "$a"); cp "$a" "$out/$n"; echo "$n" >> "$out/args"
  else
    echo "$a" >> "$out/args"
  fi
done
