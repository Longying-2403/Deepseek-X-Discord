"""花费账本：按 bot.timezone 的自然日累计，每个服务器一笔。"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from datetime import datetime
from zoneinfo import ZoneInfo

from .store import Store


class Ledger:
    def __init__(self, store: Store, tz: str):
        self.store = store
        self.tz = ZoneInfo(tz)
        self._day: str | None = None
        self._spend: dict[int, float] = {}
        self._pending: list[tuple[int, int | None, float]] = []

    def day(self, now: float) -> str:
        return datetime.fromtimestamp(now, self.tz).date().isoformat()

    def _sync(self, now: float) -> None:
        day = self.day(now)
        if day != self._day:
            self._day = day
            self._spend = self.store.spend_by_guild(day)

    def add(self, guild_id: int, cost: float, now: float) -> None:
        self._sync(now)
        self._spend[guild_id] = self._spend.get(guild_id, 0.0) + cost

    def guild_spent(self, guild_id: int, now: float) -> float:
        self._sync(now)
        return self._spend.get(guild_id, 0.0)

    def total_spent(self, now: float) -> float:
        self._sync(now)
        return sum(self._spend.values())

    def all_guilds(self, now: float) -> dict[int, float]:
        self._sync(now)
        return dict(self._spend)

    @contextmanager
    def reserve(
        self,
        guild_id: int,
        cost: float,
        now: float,
        *,
        guild_limit: float,
        total_limit: float,
        channel_id: int | None = None,
        channel_limit: float | None = None,
    ) -> Iterator[bool]:
        """在发请求前同步占住预计费用。跨午夜的请求仍占额度，直到完成时按当天的用量结算。"""
        guild = self.guild_spent(guild_id, now)
        total = self.total_spent(now)
        channel = 0.0
        for pending_guild, pending_channel, amount in self._pending:
            total += amount
            if pending_guild == guild_id:
                guild += amount
            if pending_channel == channel_id:
                channel += amount
        if channel_limit is not None and channel_id is not None:
            channel += self.store.channel_spent(self.day(now), channel_id)
            if channel >= channel_limit or channel + cost > channel_limit:
                yield False
                return
        if guild >= guild_limit or total >= total_limit or guild + cost > guild_limit or total + cost > total_limit:
            yield False
            return
        reservation = (guild_id, channel_id, cost)
        self._pending.append(reservation)
        try:
            yield True
        finally:
            self._pending.remove(reservation)
