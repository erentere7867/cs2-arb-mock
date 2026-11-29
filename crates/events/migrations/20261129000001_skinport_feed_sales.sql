-- Individual `sold` events from Skinport's public sale feed (Socket.IO).
-- The feed carries no sale time, so `received_at` is when this process
-- received the event; it is never presented as the sale time. Skinport is
-- buy-only in this simulator, so these rows are kept apart from
-- `market_sales` and never serve as peg-exit evidence.
CREATE TABLE skinport_feed_sales (
    app_id      INTEGER NOT NULL,
    sale_id     TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    payload     TEXT NOT NULL,
    PRIMARY KEY (app_id, sale_id)
) WITHOUT ROWID;

CREATE INDEX skinport_feed_sales_received ON skinport_feed_sales (app_id, received_at);
