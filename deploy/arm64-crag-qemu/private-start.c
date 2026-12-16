#define _GNU_SOURCE
#include <sched.h>
#include <unistd.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/mount.h>
#include <dirent.h>
static void check(int r,const char* name) {if(r<0){perror(name);exit(110);}}
static void put(const char* f,const char *s) {
 int fd=open(f,O_WRONLY|O_CLOEXEC);check(fd,f);
 if(write(fd,s,strlen(s))!=(ssize_t)strlen(s)){perror(f);exit(111);}
 check(close(fd),f);
}
int main(int argc,char**argv) {
 uid_t uid=getuid();gid_t gid=getgid();
 if(!uid||!gid||argc<2)return 115;
 struct stat u,m,un,mn;
 check(stat("/proc/self/ns/user",&u),"user");
 check(stat("/proc/self/ns/mnt",&m),"mnt");
 check(unshare(CLONE_NEWUSER|CLONE_NEWNS),"isolate");
 check(stat("/proc/self/ns/user",&un),"user2");
 check(stat("/proc/self/ns/mnt",&mn),"mnt2");
 if(u.st_ino==un.st_ino||m.st_ino==mn.st_ino)return 116;
 char v[128];snprintf(v,sizeof(v),"0 %u 1",uid);put("/proc/self/uid_map",v);
 put("/proc/self/setgroups","deny");snprintf(v,sizeof(v),"0 %u 1",gid);put("/proc/self/gid_map",v);
 check(mount(NULL,"/",NULL,MS_REC|MS_PRIVATE,NULL),"private");
 check(mkdir("/tmp/formats",0700),"tmp");
 check(mount("none","/tmp/formats","binfmt_misc",MS_NOSUID|MS_NODEV|MS_NOEXEC,NULL),"formats");
 DIR*d=opendir("/tmp/formats");if(!d)return 117;
 struct dirent*e;int n=0;
 while((e=readdir(d))) {
  if(!strcmp(e->d_name,".")||!strcmp(e->d_name,".."))continue;
  if(strcmp(e->d_name,"register")&&strcmp(e->d_name,"status"))return 118;
  n++;
 }
 closedir(d);if(n!=2)return 119;
 put("/tmp/formats/register",":qemu-lab:M::\\x7fELF\\x02\\x01\\x01\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x02\\x00\\x3e\\x00:\\xff\\xff\\xff\\xff\\xff\\xfe\\xfe\\x00\\xff\\xff\\xff\\xff\\xff\\xff\\xff\\xff\\xfe\\xff\\xff\\xff:/opt/qemu:POF");
 check(unshare(CLONE_NEWUSER|CLONE_NEWNS),"inner");
 snprintf(v,sizeof(v),"%u 0 1",uid);put("/proc/self/uid_map",v);
 put("/proc/self/setgroups","deny");snprintf(v,sizeof(v),"%u 0 1",gid);put("/proc/self/gid_map",v);
 if(getuid()!=uid || getgid()!=gid)return 121;
 fprintf(stderr,"private binfmt registered uid=%u gid=%u\n",getuid(),getgid());
 execv(argv[1],argv+1);perror("exec");return 120;
}
