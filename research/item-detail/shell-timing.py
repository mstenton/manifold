import subprocess,time,statistics,sys
def first(f,ext):
    for l in open(f):
        l=l.rstrip('\n')
        if l.endswith(ext): return l
flac=first('music.list','.flac'); png=first('pictures.list','.png'); ogg=first('df.list','.ogg'); rs=first('projects.list','.rs')
def t(label,*cmd,n=30):
    for _ in range(3): subprocess.run(cmd,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    xs=[]
    for _ in range(n):
        s=time.perf_counter(); subprocess.run(cmd,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL); xs.append((time.perf_counter()-s)*1e3)
    xs.sort(); print(f"{label:<46} median {statistics.median(xs):7.2f} ms  p95 {xs[int(.95*(n-1))]:7.2f} ms  min {xs[0]:6.2f}")
t("true (spawn floor, from python)","true")
t("file --mime-type flac 33MB","file","--mime-type",flac)
t("file --mime-type ogg 2.6MB","file","--mime-type",ogg)
t("file --mime-type .rs","file","--mime-type",rs)
t("file --mime-type png 4.4MB","file","--mime-type",png)
t("xdg-mime query filetype .rs","xdg-mime","query","filetype",rs)
t("gio info -a standard::content-type png","gio","info","-a","standard::content-type",png)
t("exiftool -s -j flac","exiftool","-s","-j",flac)
t("exiftool -s -j png","exiftool","-s","-j",png)
t("ffprobe -show_format flac","ffprobe","-v","quiet","-print_format","json","-show_format",flac)
t("ffprobe -show_format -show_streams ogg","ffprobe","-v","quiet","-print_format","json","-show_format","-show_streams",ogg)
t("magick identify png","magick","identify",png)
t("git status --porcelain (manifold repo)","git","-C","/home/marcus/Projects/manifold","status","--porcelain")
t("git rev-parse --show-toplevel","git","-C","/home/marcus/Projects/manifold","rev-parse","--show-toplevel")
t("pacman -Qo /usr/bin/git","pacman","-Qo","/usr/bin/git")
t("whatis ls","whatis","ls")
t("man -w ls","man","-w","ls")
t("ls --help | head (--help one-liner)","sh","-c","ls --help | head -1")
