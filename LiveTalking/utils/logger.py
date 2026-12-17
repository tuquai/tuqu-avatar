"""The LiveTalking log: INFO and above go to livetalking.log in the working directory.

LIVE_LOG_LEVEL (DEBUG, INFO, WARNING, ...) sets the logger's level; at the default INFO, debug
records are not even built.
"""
import logging
import os

logger = logging.getLogger(__name__)
logger.setLevel(getattr(logging, os.environ.get("LIVE_LOG_LEVEL", "INFO").upper(), logging.INFO))

_file = logging.FileHandler("livetalking.log", encoding="utf-8")
_file.setLevel(logging.INFO)
_file.setFormatter(logging.Formatter("%(asctime)s - %(name)s - %(levelname)s - %(message)s"))
logger.addHandler(_file)
