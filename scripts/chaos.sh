#!/bin/bash
# Chaos scenarios for fil. Usage: chaos.sh <fil-bin> <workdir>
FIL=$1; W=$2; rm -rf "$W"; mkdir -p "$W"; cd "$W"
f() { "$FIL" "$@"; }
say() { printf '\n### %s\n' "$*"; }
"$FIL" init >/dev/null

say "1. 12 agents land at the same time, 5 rounds (each touches its own file + one shared file)"
N=12
for i in $(seq $N); do f workspace add a$i a$i >/dev/null; done
for round in 1 2 3 4 5; do
  for i in $(seq $N); do
    ( cd a$i && echo "r$round" >> own$i.txt && echo "a$i r$round" > shared_$((i % 3)).txt &&
      f commit -m "a$i r$round" >/dev/null 2>&1; f land >/dev/null 2>err; echo $? >> ../codes; grep -h . err >> ../errs ) &
  done
  wait
done
echo "exit codes:"; sort codes | uniq -c; sort -u errs | head
echo "trunk changesets: $(f log main -n 0 | wc -l)"
for i in $(seq $N); do f cat main own$i.txt >/dev/null 2>&1 || echo "own$i.txt not on main (agent still in conflict)"; done
# every landed own file must have 5 lines once everyone finishes resolving
for i in $(seq $N); do (cd a$i && f land >/dev/null 2>&1); done
missing=0; for i in $(seq $N); do n=$(f cat main own$i.txt 2>/dev/null | wc -l | tr -d ' '); [ "$n" = 5 ] || { echo "own$i.txt has $n/5 lines on main"; missing=1; }; done
[ $missing = 0 ] && echo "all own files complete"

say "2. kill -9 during land, 30 times; repo must stay readable and consistent"
f workspace add k k >/dev/null
for t in $(seq 30); do
  (cd k && for j in $(seq 50); do echo "$t $j $RANDOM" > k_$j.txt; done; f commit -m "k$t" >/dev/null 2>&1)
  (cd k && exec "$FIL" land >/dev/null 2>&1) & pid=$!
  sleep 0.0$((RANDOM % 9)); kill -9 $pid 2>/dev/null; wait $pid 2>/dev/null
  out=$(cd k && f status 2>&1) || echo "status broken after kill $t: $out"
  f log main -n 0 >/dev/null 2>&1 || echo "log broken after kill $t"
done
(cd k && f land 2>&1 | tail -1; f status | head -3)
ls .fil/tmp | wc -l | xargs echo "leftover tmp files:"
ls .fil/locks 2>/dev/null | xargs echo "leftover locks:"

say "3. kill -9 during commit (snapshot of 2000 files)"
f workspace add big big >/dev/null
(cd big && for j in $(seq 2000); do echo $j > f$j; done)
for t in $(seq 10); do
  (cd big && echo $t >> f1 && exec "$FIL" commit -m "c$t" >/dev/null 2>&1) & pid=$!
  sleep 0.0$((RANDOM % 9)); kill -9 $pid 2>/dev/null; wait $pid 2>/dev/null
done
(cd big && f status | head -2; f commit -m final 2>&1 | tail -1; f land 2>&1 | tail -1)

say "4. truncated / corrupted object"
obj=$(find .fil/objects -type f | head -1)
cp "$obj" /tmp/fil-chaos-obj.bak; : > "$obj"
(cd a1 && f log main -n 3 2>&1 | head -3; f status 2>&1 | head -2; f land 2>&1 | head -2)
f ls main 2>&1 | head -2
cp /tmp/fil-chaos-obj.bak "$obj"

say "5. ref file garbage"
cp .fil/refs/main /tmp/fil-chaos-ref.bak; echo garbage > .fil/refs/main
f log 2>&1 | head -2; (cd a1 && f land 2>&1 | head -2)
cp /tmp/fil-chaos-ref.bak .fil/refs/main

say "6. workspace folder deleted behind fil's back"
f workspace add gone gone >/dev/null; rm -rf gone
f workspace list | grep gone; f workspace remove gone 2>&1; f workspace add gone gone 2>&1

say "7. workspace .fil pointer deleted / repo moved"
f workspace add p p >/dev/null; rm p/.fil; (cd p && f status 2>&1)
cp -R "$W" "$W-moved" 2>/dev/null; (cd "$W-moved/a1" && f status 2>&1 | head -2; echo x > moved.txt; f commit -m moved 2>&1; f land 2>&1); rm -rf "$W-moved"

say "8. read-only repository"
chmod -R a-w .fil; (cd a1 && echo ro >> own1.txt; f status 2>&1 | head -2; f commit -m ro 2>&1 | head -2); chmod -R u+w .fil

say "9. huge single file (200 MB) and a 0-byte file"
f workspace add h h >/dev/null
(cd h && dd if=/dev/urandom of=huge.bin bs=1m count=200 2>/dev/null && : > zero && /usr/bin/time -p "$FIL" commit -m huge 2>&1 | tr '\n' ' '; echo; /usr/bin/time -p "$FIL" land 2>&1 | tr '\n' ' '; echo)

say "10. verify command that leaves a child running and one that times out"
(cd a2 && echo v >> own2.txt && f commit -m v >/dev/null && f land --verify "sleep 30" --verify-timeout 2s; echo "exit $?")

say "11. clock/claim chaos: claim with ttl 0s, negative, garbage"
(cd a3 && f claim x --ttl 0s; echo "exit $?"; f claim x --ttl -5m; echo "exit $?"; f claim x --ttl soon; echo "exit $?")

say "12. undo storm: 40 random undos then state must be landable"
(cd a4 && for j in $(seq 40); do f undo >/dev/null 2>&1; done; f status | head -3; f commit -m after-undo 2>&1 | tail -1; f land 2>&1 | tail -1)

say "13. interleaved land + repack"
for i in 5 6 7 8; do (cd a$i && echo z >> own$i.txt && f commit -m z >/dev/null && f land >/dev/null 2>&1; echo "land a$i $?") & done
f repack >/dev/null 2>&1 & f repack --all 2>&1 | tail -1; wait
f log main -n 0 >/dev/null && echo "log ok after repack race"
for i in $(seq $N); do f cat main own$i.txt >/dev/null 2>&1 || echo "own$i.txt not on main after repack (agent still in conflict)"; done
