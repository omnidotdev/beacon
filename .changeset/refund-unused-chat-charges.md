---
"beacon-gateway": patch
---

Web chat and scheduled runs now refund the AI credits of model calls a turn could not use: the first answer when Beacon had to ask once more, and every call of a turn that ends with `answer_failed` ("Beacon couldn't finish that reply. Please try again.") or breaks off on a fault. A refusal, a reply cut off at the length limit, a turn stopped for lack of credits or a paid plan, and a turn the user stops keep their charges. Refunds are capped per workspace at 10 failed turns and $5 of model spend per UTC day.
