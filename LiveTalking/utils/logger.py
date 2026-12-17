import logging
import os

# 配置日志器
logger = logging.getLogger(__name__)
# INFO by default: the handler below already drops DEBUG, but a DEBUG logger still builds every
# record before that. LIVE_LOG_LEVEL=DEBUG restores the old level.
logger.setLevel(getattr(logging, os.environ.get("LIVE_LOG_LEVEL", "INFO").upper(), logging.INFO))
formatter = logging.Formatter('%(asctime)s - %(name)s - %(levelname)s - %(message)s')
fhandler = logging.FileHandler('livetalking.log', encoding="utf-8")  # 可以改为StreamHandler输出到控制台或多个Handler组合使用等。
fhandler.setFormatter(formatter)
fhandler.setLevel(logging.INFO)
logger.addHandler(fhandler)

# handler = logging.StreamHandler()
# handler.setLevel(logging.DEBUG)
# sformatter = logging.Formatter('%(asctime)s - %(levelname)s - %(message)s')
# handler.setFormatter(sformatter)
# logger.addHandler(handler)