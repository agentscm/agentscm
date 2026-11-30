-- requires: repository_scope
-- requires: handoff_lapse_untold
-- A handoff's holder is a session intent or, since #353, a Work: a session with Work holds its
-- files through the Work's reservation. `holder_intent` names either, so it loses its key to
-- hub_intents.
ALTER TABLE hub_handoffs DROP CONSTRAINT hub_handoffs_holder_intent_fkey;
