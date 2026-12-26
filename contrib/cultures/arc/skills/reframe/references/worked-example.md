# Worked example: the land queue, from trains to a gut

The land queue had been analysed for days as trains leaving a station: train width, departures, who boards. Cures in
that frame (wider trains, faster departures) did not move landed lanes per hour.

## Body / homeostasis, walked

Mapping: tips are food; the pre-check is the stomach; the train is the intestine; landed commits are what is
absorbed; red trains are what is expelled; the lead's timed overrides are doses.

1. **Diet, not colon.** Some tips were over 4,000 lines across 70 or more files, and merge-forward tips carried
   already-landed work back in to be digested again. Prediction: red rate rises with tip size. Check: red rate by tip
   size bucket from the land ledger.
2. **No satiety signal.** After a pause, intake refilled at about 35 tips an hour against about 12 absorbed. A depth
   sensor existed; nothing told seats to stop or to stack their work. Action: add an effector on the depth sensor.
3. **Dose dependency.** The lead's timed overrides, recorded as doses in fab's own ledger, kept the automatic
   regulation from ever running, and when one dose lapsed the value fell somewhere worse than either setting.
   Action: let the automatic control run and measure it, instead of dosing.
4. **Digest before absorb.** Full trains went red because undigested tips skipped the stomach and went straight into
   the intestine. Action: require every tip to pass the pre-check before boarding.

The question "is there a tapeworm?" also paid: pre-checks that end with no verdict use cores and absorb nothing.
Action: find and end verdict-less pre-checks.

## Back home

Translated into the train vocabulary as a to-do list: size limits or splits for large tips; a boarding stop driven by
queue depth; overrides retired in favour of the automatic control; pre-check required before boarding; pre-checks
without a verdict ended and counted.

## Which frame paid

Body paid: it named four causes the train frame had no word for (input quality, satiety, dependency, a parasite).
Trains had only ever offered capacity and schedule knobs.
